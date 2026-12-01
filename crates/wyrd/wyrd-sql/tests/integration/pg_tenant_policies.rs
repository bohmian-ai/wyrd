mod pg_tests {
    //! Tenant resource policy lifecycle under FORCE RLS: creation rows,
    //! expected-revision writes from both sources, refresh claim fencing,
    //! the member limit, pricing scheduling and tenant deletion.
    //!
    //! Skipped automatically when the database environment is unset.

    use std::num::NonZeroU32;
    use std::num::NonZeroU64;

    use chrono::{Datelike as _, Timelike as _, Utc};
    use sqlx::postgres::PgListener;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::accounting::{AccountingPeriod, BudgetExhaustionAction, Decimal};
    use wyrd_spec::gateway::CurrencyCode;
    use wyrd_spec::ids::TenantPolicyRevisionId;
    use wyrd_spec::tenant_policy::{
        IngressBudget, StorageCapacityBudget, TenantPolicySnapshot, TenantPolicySnapshotV1,
        TenantResourcePolicyV1, UsagePricing, UsagePricingDocument,
    };
    use wyrd_sql::queries::tenant_policies::{
        self, ResourceWrite, TenantPolicyClaim, TenantPolicyRow,
    };

    /// Skip when no database is configured, matching the sibling suites.
    fn database_url() -> Option<String> {
        std::env::var("WYRD_DATABASE_URL").ok()
    }

    /// Rules with a tracking ingress budget.
    fn tracking_budget() -> TenantResourcePolicyV1 {
        TenantResourcePolicyV1 {
            bifrost_ingress: Some(IngressBudget {
                period: AccountingPeriod::CalendarMonthUtc,
                bytes: NonZeroU64::new(1_000).expect("non-zero"),
                on_exhaustion: BudgetExhaustionAction::AllowAndReport,
            }),
            ..TenantResourcePolicyV1::default()
        }
    }

    /// Rules with a rejecting storage budget.
    fn rejecting_storage() -> TenantResourcePolicyV1 {
        TenantResourcePolicyV1 {
            object_storage: Some(StorageCapacityBudget {
                bytes: NonZeroU64::new(5_000).expect("non-zero"),
                on_exhaustion: BudgetExhaustionAction::Reject,
            }),
            ..TenantResourcePolicyV1::default()
        }
    }

    /// Rules carrying only a member limit.
    fn members(limit: u32) -> TenantResourcePolicyV1 {
        TenantResourcePolicyV1 {
            member_limit: NonZeroU32::new(limit),
            ..TenantResourcePolicyV1::default()
        }
    }

    /// `tenant`'s scheduling row as the worker and replicas see it.
    #[derive(Debug, sqlx::FromRow)]
    struct Schedule {
        policy_revision: Uuid,
        has_budget: bool,
        due: bool,
        leased: bool,
        snapshot: Option<serde_json::Value>,
    }

    async fn schedule(fixture: &PgFixture, tenant: DataTenantId) -> Option<Schedule> {
        sqlx::query_as(
            "SELECT policy_revision, has_budget,
                    next_refresh_at <= statement_timestamp() AS due,
                    lease_token IS NOT NULL AS leased, snapshot
               FROM wyrd.tenant_policy_snapshots WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .fetch_optional(&fixture.superuser_pool().expect("superuser pool"))
        .await
        .expect("schedule reads")
    }

    async fn policy(fixture: &PgFixture, tenant: DataTenantId) -> TenantPolicyRow {
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        tenant_policies::tenant_policy(&mut conn, tenant)
            .await
            .expect("policy reads")
            .expect("policy row exists")
    }

    async fn write(
        fixture: &PgFixture,
        tenant: DataTenantId,
        expected: Uuid,
        rules: &TenantResourcePolicyV1,
    ) -> Option<TenantPolicyRow> {
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        let row = tenant_policies::write_resources(
            &mut conn,
            tenant,
            expected,
            ResourceWrite::Tenant(rules),
        )
        .await
        .expect("tenant write runs");
        conn.commit().await.expect("commit");
        row
    }

    async fn write_operator(
        fixture: &PgFixture,
        tenant: DataTenantId,
        expected: Uuid,
        rules: &TenantResourcePolicyV1,
    ) -> Option<TenantPolicyRow> {
        let mut conn = fixture
            .operator_pool()
            .begin_platform_audited()
            .await
            .expect("operator conn");
        let row = tenant_policies::write_resources(
            &mut conn,
            tenant,
            expected,
            ResourceWrite::Operator(rules),
        )
        .await
        .expect("operator write runs");
        conn.commit().await.expect("commit");
        row
    }

    async fn claim(fixture: &PgFixture, lease_secs: f64) -> Vec<TenantPolicyClaim> {
        tenant_policies::claim_due_tenant_policies(fixture.operator_pool(), 256, lease_secs)
            .await
            .expect("claim runs")
    }

    fn snapshot_for(claim: &TenantPolicyClaim) -> TenantPolicySnapshot {
        TenantPolicySnapshot::V1(TenantPolicySnapshotV1 {
            policy_revision: TenantPolicyRevisionId::new(claim.policy_revision)
                .expect("revision is a UUIDv7"),
            meter_version: 1,
            ingress_day: None,
            ingress_month: None,
            storage: None,
        })
    }

    /// Publishes one result through the bulk publish; `true` when it landed.
    async fn publish(
        fixture: &PgFixture,
        claim: &TenantPolicyClaim,
        snapshot: TenantPolicySnapshot,
    ) -> bool {
        let published = tenant_policies::publish_tenant_policy_snapshots(
            fixture.operator_pool(),
            &[(claim.clone(), snapshot)],
            60.0,
        )
        .await
        .expect("publish runs");
        published == [claim.data_tenant_id]
    }

    async fn seed(fixture: &PgFixture, name: &str) -> DataTenantId {
        let slug = format!("{name}-{}", DataTenantId::new_v7().as_uuid().simple());
        fixture
            .seed_additional_tenant(&slug)
            .await
            .expect("tenant seeds")
    }

    /// Creation writes the default policy and its one scheduling row with the
    /// same revision; a tenant without budgets is never due work.
    #[tokio::test]
    async fn tenant_creation_inserts_default_policy_and_schedule_row() {
        if database_url().is_none() {
            return;
        }
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = seed(&fixture, "policy-create").await;

        let row = policy(&fixture, tenant).await;
        assert_eq!(row.resources.0, TenantResourcePolicyV1::default());
        assert_eq!(row.operator_resources.0, TenantResourcePolicyV1::default());
        assert!(
            TenantPolicyRevisionId::new(row.revision).is_ok(),
            "the minted revision is a UUIDv7"
        );
        let schedule = schedule(&fixture, tenant).await.expect("schedule row");
        assert_eq!(schedule.policy_revision, row.revision);
        assert!(!schedule.has_budget);
        assert!(
            schedule.snapshot.is_none(),
            "no snapshot means not measured"
        );
        assert!(
            claim(&fixture, 120.0)
                .await
                .iter()
                .all(|claim| claim.data_tenant_id != tenant.as_uuid()),
            "a budget-free tenant is not claimed"
        );
    }

    /// Both sources evaluate into one revision: each write preserves the other
    /// source, has_budget covers either, a stale write changes nothing, and a
    /// tenant session cannot change the operator source or another tenant.
    #[tokio::test]
    async fn resource_writes_preserve_sources_and_reject_stale_revisions() {
        if database_url().is_none() {
            return;
        }
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = seed(&fixture, "policy-sources").await;
        let other = seed(&fixture, "policy-other").await;
        let created = policy(&fixture, tenant).await;

        let enabled = write(&fixture, tenant, created.revision, &tracking_budget())
            .await
            .expect("current revision writes");
        assert_ne!(enabled.revision, created.revision);
        let row = schedule(&fixture, tenant).await.expect("schedule row");
        assert!(row.has_budget, "a tracking budget counts");
        assert!(row.due, "an enabled budget is due at once");
        assert_eq!(row.policy_revision, enabled.revision);

        assert!(
            write(&fixture, tenant, created.revision, &rejecting_storage())
                .await
                .is_none(),
            "a stale expected revision loses"
        );
        assert_eq!(policy(&fixture, tenant).await, enabled, "nothing changed");

        let operated = write_operator(&fixture, tenant, enabled.revision, &rejecting_storage())
            .await
            .expect("operator writes current revision");
        assert_eq!(operated.resources.0, tracking_budget(), "tenant rules kept");
        assert_eq!(operated.operator_resources.0, rejecting_storage());

        let disabled = write(
            &fixture,
            tenant,
            operated.revision,
            &TenantResourcePolicyV1::default(),
        )
        .await
        .expect("tenant disables its budget");
        assert_eq!(
            disabled.operator_resources.0,
            rejecting_storage(),
            "operator rules kept"
        );
        assert!(
            schedule(&fixture, tenant).await.expect("row").has_budget,
            "the operator budget keeps the tenant budgeted"
        );

        let cleared = write_operator(
            &fixture,
            tenant,
            disabled.revision,
            &TenantResourcePolicyV1::default(),
        )
        .await
        .expect("operator clears its budget");
        let row = schedule(&fixture, tenant).await.expect("row");
        assert!(!row.has_budget, "no source has a budget");
        assert_eq!(row.policy_revision, cleared.revision);

        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        let refused = sqlx::query(
            "UPDATE wyrd.tenant_policies SET operator_resources = '{\"member_limit\": 1000}'",
        )
        .execute(&mut **conn.transaction())
        .await
        .expect_err("a tenant session cannot change operator rules");
        assert_eq!(
            refused
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::code)
                .as_deref(),
            Some("42501")
        );
        drop(conn);

        let other_row = policy(&fixture, other).await;
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        let crossed = tenant_policies::write_resources(
            &mut conn,
            other,
            other_row.revision,
            ResourceWrite::Tenant(&tracking_budget()),
        )
        .await
        .expect("cross-tenant write runs");
        conn.commit().await.expect("commit");
        assert!(crossed.is_none(), "RLS hides another tenant's row");
        assert_eq!(policy(&fixture, other).await, other_row);
    }

    /// Two writers holding the same expected revision: exactly one wins.
    #[tokio::test]
    async fn concurrent_writes_with_one_expected_revision_admit_one() {
        if database_url().is_none() {
            return;
        }
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = seed(&fixture, "policy-race").await;
        let expected = policy(&fixture, tenant).await.revision;

        let (tracking, storage) = (tracking_budget(), rejecting_storage());
        let (first, second) = tokio::join!(
            write(&fixture, tenant, expected, &tracking),
            write(&fixture, tenant, expected, &storage),
        );
        let winner = match (first, second) {
            (Some(winner), None) | (None, Some(winner)) => winner,
            other => panic!("exactly one write must win, got {other:?}"),
        };
        assert_eq!(policy(&fixture, tenant).await, winner);
        assert_eq!(
            schedule(&fixture, tenant)
                .await
                .expect("row")
                .policy_revision,
            winner.revision
        );
    }

    /// A claim publishes only under its live lease and the still-effective
    /// revision; a replaced revision or lapsed lease discards the result,
    /// and a failed attempt keeps the last published snapshot.
    #[tokio::test]
    async fn refresh_claims_publish_only_under_live_matching_lease() {
        if database_url().is_none() {
            return;
        }
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = seed(&fixture, "policy-claims").await;
        let created = policy(&fixture, tenant).await;
        let enabled = write(&fixture, tenant, created.revision, &tracking_budget())
            .await
            .expect("budget enabled");
        let mine = |claims: Vec<TenantPolicyClaim>| {
            claims
                .into_iter()
                .find(|claim| claim.data_tenant_id == tenant.as_uuid())
        };

        let stale = mine(claim(&fixture, 120.0).await).expect("due tenant is claimed");
        assert_eq!(stale.policy_revision, enabled.revision);
        assert_eq!(stale.resources.0, tracking_budget());
        assert!(
            mine(claim(&fixture, 120.0).await).is_none(),
            "a leased tenant is not claimed twice"
        );

        let edited = write(&fixture, tenant, enabled.revision, &rejecting_storage())
            .await
            .expect("edit while claimed");
        assert!(
            !publish(&fixture, &stale, snapshot_for(&stale)).await,
            "a replaced revision discards the stale result"
        );
        assert!(
            schedule(&fixture, tenant)
                .await
                .expect("row")
                .snapshot
                .is_none()
        );

        let current = mine(claim(&fixture, 120.0).await).expect("edit made it due");
        assert_eq!(current.policy_revision, edited.revision);
        let published = snapshot_for(&current);
        assert!(publish(&fixture, &current, published.clone()).await);
        let row = schedule(&fixture, tenant).await.expect("row");
        assert!(!row.due && !row.leased, "next refresh is scheduled");
        assert_eq!(
            row.snapshot,
            Some(serde_json::to_value(&published).expect("snapshot json"))
        );

        sqlx::query(
            "UPDATE wyrd.tenant_policy_snapshots SET next_refresh_at = statement_timestamp()
              WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .execute(&fixture.superuser_pool().expect("superuser pool"))
        .await
        .expect("make due");
        let lapsed = mine(claim(&fixture, 0.0).await).expect("due again");
        assert!(
            !publish(&fixture, &lapsed, snapshot_for(&lapsed)).await,
            "a lapsed lease cannot publish"
        );
        let failed = mine(claim(&fixture, 120.0).await).expect("lapsed lease is reclaimed");
        tenant_policies::release_tenant_policy_claim(fixture.operator_pool(), &lapsed, 0.0)
            .await
            .expect("stale release runs");
        assert!(
            schedule(&fixture, tenant).await.expect("row").leased,
            "a stale release leaves the live claim"
        );
        tenant_policies::release_tenant_policy_claim(fixture.operator_pool(), &failed, 60.0)
            .await
            .expect("release runs");
        let row = schedule(&fixture, tenant).await.expect("row");
        assert!(!row.leased && !row.due, "the failure retries later");
        assert_eq!(
            row.snapshot,
            Some(serde_json::to_value(&published).expect("snapshot json")),
            "a failed attempt keeps the last published snapshot"
        );

        sqlx::query(
            "UPDATE wyrd.tenant_policy_snapshots SET next_refresh_at = statement_timestamp()
              WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .execute(&fixture.superuser_pool().expect("superuser pool"))
        .await
        .expect("make due");
        let held = mine(claim(&fixture, 120.0).await).expect("due again");
        let disabled = write(
            &fixture,
            tenant,
            edited.revision,
            &TenantResourcePolicyV1::default(),
        )
        .await
        .expect("budget disabled while claimed");
        let row = schedule(&fixture, tenant).await.expect("row");
        assert!(
            !row.has_budget && !row.leased && row.snapshot.is_none(),
            "disabling drops the claim and the measured snapshot"
        );
        let reenabled = write(&fixture, tenant, disabled.revision, &rejecting_storage())
            .await
            .expect("budget re-enabled");
        assert!(
            !publish(&fixture, &held, snapshot_for(&held)).await,
            "a calculation from before the disable cannot publish"
        );
        let row = schedule(&fixture, tenant).await.expect("row");
        assert_eq!(row.policy_revision, reenabled.revision);
        assert!(
            row.has_budget && row.due && row.snapshot.is_none(),
            "re-enabling starts unmeasured, never from the old result"
        );
    }

    /// One bulk publish lands every live claim on its current revision and
    /// discards a replaced-revision claim and a lapsed claim beside them,
    /// leaving both to be measured again.
    #[tokio::test]
    async fn bulk_publish_lands_live_claims_beside_stale_ones() {
        if database_url().is_none() {
            return;
        }
        let fixture = PgFixture::start().await.expect("fixture starts");
        let mut tenants = Vec::new();
        for name in ["bulk-live", "bulk-edited", "bulk-lapsed"] {
            let tenant = seed(&fixture, name).await;
            let created = policy(&fixture, tenant).await;
            write(&fixture, tenant, created.revision, &tracking_budget())
                .await
                .expect("budget enabled");
            tenants.push(tenant);
        }
        let [live, edited, lapsed] = tenants[..] else {
            unreachable!("three tenants seeded")
        };
        let claim_of = |claims: &[TenantPolicyClaim], tenant: DataTenantId| {
            claims
                .iter()
                .find(|claim| claim.data_tenant_id == tenant.as_uuid())
                .cloned()
                .expect("tenant claimed")
        };
        let held = claim(&fixture, 120.0).await;
        let (live_claim, edited_claim) = (claim_of(&held, live), claim_of(&held, edited));
        sqlx::query(
            "UPDATE wyrd.tenant_policy_snapshots
                SET lease_expires_at = statement_timestamp() - interval '1 second',
                    next_refresh_at = statement_timestamp() - interval '1 second'
              WHERE data_tenant_id = $1",
        )
        .bind(lapsed.as_uuid())
        .execute(&fixture.superuser_pool().expect("superuser pool"))
        .await
        .expect("lapse the lease");
        let lapsed_claim = claim_of(&held, lapsed);
        let replaced = write(
            &fixture,
            edited,
            edited_claim.policy_revision,
            &rejecting_storage(),
        )
        .await
        .expect("edit while claimed");

        let results: Vec<_> = [&edited_claim, &live_claim, &lapsed_claim]
            .into_iter()
            .map(|claim| (claim.clone(), snapshot_for(claim)))
            .collect();
        let published = tenant_policies::publish_tenant_policy_snapshots(
            fixture.operator_pool(),
            &results,
            60.0,
        )
        .await
        .expect("publish runs");

        assert_eq!(published, [live.as_uuid()], "only the live claim lands");
        let row = schedule(&fixture, live).await.expect("row");
        assert!(!row.due && !row.leased);
        assert_eq!(
            row.snapshot,
            Some(serde_json::to_value(snapshot_for(&live_claim)).expect("snapshot json"))
        );
        let row = schedule(&fixture, edited).await.expect("row");
        assert_eq!(row.policy_revision, replaced.revision);
        assert!(
            row.due && row.snapshot.is_none(),
            "the edit is measured anew"
        );
        let row = schedule(&fixture, lapsed).await.expect("row");
        assert!(
            row.due && row.snapshot.is_none(),
            "the lapsed claim is due again"
        );
        let reclaimed = claim(&fixture, 120.0).await;
        assert_eq!(
            claim_of(&reclaimed, edited).policy_revision,
            replaced.revision
        );
        assert_ne!(
            claim_of(&reclaimed, lapsed).lease_token,
            lapsed_claim.lease_token
        );
    }

    /// The smaller of both sources' member limits refuses one more
    /// non-deleted member; deleted members do not count.
    #[tokio::test]
    async fn member_limit_refuses_the_member_past_the_smaller_limit() {
        if database_url().is_none() {
            return;
        }
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = seed(&fixture, "policy-members").await;
        let created = policy(&fixture, tenant).await;
        let tenant_limited = write(&fixture, tenant, created.revision, &members(3))
            .await
            .expect("tenant limit");
        write_operator(&fixture, tenant, tenant_limited.revision, &members(2))
            .await
            .expect("operator limit");

        let insert = |email: &'static str, status: &'static str| {
            let fixture = &fixture;
            async move {
                let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
                let result = sqlx::query(
                    "INSERT INTO wyrd.auth_users (id, data_tenant_id, email, auth_type, status)
                     VALUES ($1, $2, $3, 'password', $4)",
                )
                .bind(Uuid::now_v7())
                .bind(tenant.as_uuid())
                .bind(email)
                .bind(status)
                .execute(&mut **conn.transaction())
                .await;
                if result.is_ok() {
                    conn.commit().await.expect("commit");
                }
                result.map(|_| ())
            }
        };
        insert("gone@example.test", "deleted")
            .await
            .expect("deleted rows do not count");
        insert("one@example.test", "active")
            .await
            .expect("first member");
        insert("two@example.test", "suspended")
            .await
            .expect("second member");
        let refused = insert("three@example.test", "active")
            .await
            .expect_err("the operator's smaller limit refuses a third member");
        let database = refused.as_database_error().expect("database error");
        assert_eq!(database.code().as_deref(), Some("23514"));
        assert_eq!(database.constraint(), Some("auth_users_member_limit"));
    }

    /// Pricing takes effect at the next UTC month start, one revision per
    /// month; tenants read it but cannot write it.
    #[tokio::test]
    async fn pricing_schedules_next_month_and_is_operator_written() {
        if database_url().is_none() {
            return;
        }
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = seed(&fixture, "policy-pricing").await;
        let document = |fee: &str| {
            UsagePricingDocument::V1(UsagePricing {
                currency: CurrencyCode::new("USD").expect("currency"),
                base_fee: fee.parse::<Decimal>().expect("decimal"),
                bifrost_ingress: None,
                object_storage: None,
            })
        };

        let mut conn = fixture
            .operator_pool()
            .begin_platform_audited()
            .await
            .expect("operator conn");
        let first = tenant_policies::put_usage_pricing(&mut conn, tenant, &document("10"))
            .await
            .expect("pricing scheduled");
        let replaced = tenant_policies::put_usage_pricing(&mut conn, tenant, &document("12"))
            .await
            .expect("pricing replaced");
        conn.commit().await.expect("commit");
        let now = Utc::now();
        let starts = replaced.effective_from;
        assert_eq!((starts.day(), starts.hour(), starts.minute()), (1, 0, 0));
        assert!(starts > now && starts.signed_duration_since(now).num_days() <= 31);
        assert_eq!(first.effective_from, starts);
        assert_ne!(first.revision, replaced.revision);

        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        let schedule = tenant_policies::usage_pricing_schedule(&mut conn, tenant)
            .await
            .expect("tenant reads pricing");
        assert_eq!(schedule, vec![replaced], "one revision per month");
        tenant_policies::put_usage_pricing(&mut conn, tenant, &document("0"))
            .await
            .expect_err("a tenant session cannot write pricing");
    }

    /// The usage report reads one month's pinned pricing with the tenant's
    /// SYSTEM principal: a revision written two months ago prices that
    /// month and this one, an edit made now prices only next month, a month
    /// before any revision has none, and another tenant reads none of it.
    #[tokio::test]
    async fn the_report_reads_the_revision_pinned_to_its_month() {
        if database_url().is_none() {
            return;
        }
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = seed(&fixture, "policy-pinned").await;
        let other = seed(&fixture, "policy-unpriced").await;
        let document = |fee: &str| {
            UsagePricingDocument::V1(UsagePricing {
                currency: CurrencyCode::new("USD").expect("currency"),
                base_fee: fee.parse::<Decimal>().expect("decimal"),
                bifrost_ingress: None,
                object_storage: None,
            })
        };
        let schedule = |fee: &'static str| {
            let fixture = &fixture;
            async move {
                let mut conn = fixture
                    .operator_pool()
                    .begin_platform_audited()
                    .await
                    .expect("operator conn");
                let row = tenant_policies::put_usage_pricing(&mut conn, tenant, &document(fee))
                    .await
                    .expect("pricing scheduled");
                conn.commit().await.expect("commit");
                row
            }
        };
        let earlier = schedule("10").await;
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let mut backdate = superuser.begin().await.expect("backdate transaction");
        sqlx::query("SET LOCAL app.operator = 'on'")
            .execute(&mut *backdate)
            .await
            .expect("operator session");
        sqlx::query(
            "UPDATE wyrd.usage_pricing_revisions
                SET effective_from = ((effective_from AT TIME ZONE 'UTC')
                    - interval '3 months') AT TIME ZONE 'UTC'
              WHERE revision = $1",
        )
        .bind(earlier.revision)
        .execute(&mut *backdate)
        .await
        .expect("the earlier revision dates two months back");
        backdate.commit().await.expect("backdate commits");
        let later = schedule("12").await;

        let month = |offset: i32| {
            let (start, _) = AccountingPeriod::CalendarMonthUtc
                .bounds(Utc::now())
                .expect("this month");
            if offset < 0 {
                start - chrono::Months::new(offset.unsigned_abs())
            } else {
                start + chrono::Months::new(offset.unsigned_abs())
            }
        };
        let read = |reader: DataTenantId, at| {
            let fixture = &fixture;
            async move {
                let mut conn = fixture.tenant_conn_for(reader).await.expect("tenant conn");
                tenant_policies::usage_report_reader(&mut conn, tenant, at)
                    .await
                    .expect("the report reads")
            }
        };
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        let system = wyrd_sql::queries::auth::service_accounts::system_principal_id(&mut conn)
            .await
            .expect("system principal reads");
        drop(conn);
        assert!(system.is_some(), "a tenant has a SYSTEM principal");

        let revision = |found: (Option<Uuid>, Option<tenant_policies::UsagePricingRow>)| {
            assert_eq!(
                found.0, system,
                "the same statement resolves the SYSTEM principal"
            );
            found.1.map(|row| row.revision)
        };
        assert_eq!(revision(read(tenant, month(-3)).await), None);
        for offset in [-2, -1, 0] {
            assert_eq!(
                revision(read(tenant, month(offset)).await),
                Some(earlier.revision),
                "month {offset} keeps the revision in effect at its start"
            );
        }
        assert_eq!(
            revision(read(tenant, month(1)).await),
            Some(later.revision),
            "an edit applies from the next month"
        );
        let (_, foreign) = read(other, month(1)).await;
        assert_eq!(foreign, None, "pricing never crosses tenants");
    }

    /// Policy changes hint replicas after commit; claims and publication
    /// bookkeeping hint only when the published snapshot changes. Deleting a
    /// tenant cascades both rows and hints its removal.
    #[tokio::test]
    async fn changes_notify_and_tenant_deletion_cascades() {
        if database_url().is_none() {
            return;
        }
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let tenant = DataTenantId::new_v7();
        sqlx::query(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
             VALUES ($1, $2, 'Doomed', 'active')",
        )
        .bind(tenant.as_uuid())
        .bind(format!("doomed-{}", tenant.as_uuid().simple()))
        .execute(fixture.operator_pool().pool())
        .await
        .expect("tenant inserts");
        let mut listener = PgListener::connect_with(&superuser)
            .await
            .expect("listener");
        listener.listen("wyrd_tenant_policy").await.expect("listen");

        let created = policy(&fixture, tenant).await;
        write(&fixture, tenant, created.revision, &tracking_budget())
            .await
            .expect("budget enabled");
        let hint = listener.recv().await.expect("hint");
        assert_eq!(hint.payload(), tenant.as_uuid().to_string());
        let claimed = claim(&fixture, 120.0)
            .await
            .into_iter()
            .find(|claim| claim.data_tenant_id == tenant.as_uuid())
            .expect("claimed");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), listener.recv())
                .await
                .is_err(),
            "a claim does not hint"
        );
        assert!(publish(&fixture, &claimed, snapshot_for(&claimed)).await);
        assert_eq!(
            listener.recv().await.expect("hint").payload(),
            tenant.as_uuid().to_string()
        );

        sqlx::query("DELETE FROM platform.tenants WHERE data_tenant_id = $1")
            .bind(tenant.as_uuid())
            .execute(&superuser)
            .await
            .expect("tenant deletes");
        assert_eq!(
            listener.recv().await.expect("hint").payload(),
            tenant.as_uuid().to_string()
        );
        assert!(
            schedule(&fixture, tenant).await.is_none(),
            "schedule row cascades"
        );
        let mut conn = fixture
            .operator_pool()
            .begin_platform_audited()
            .await
            .expect("operator conn");
        assert!(
            tenant_policies::tenant_policy(&mut conn, tenant)
                .await
                .expect("policy reads")
                .is_none(),
            "policy row cascades"
        );
    }
}
