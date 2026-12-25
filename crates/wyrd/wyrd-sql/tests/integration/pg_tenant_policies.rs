mod pg_tests {
    //! Tenant resource policy lifecycle under FORCE RLS: creation rows,
    //! expected-revision writes from both sources, refresh claim fencing,
    //! the member limit, pricing scheduling and tenant deletion.
    //!
    //! Without a database these cases fail at fixture start rather than pass.

    use std::num::NonZeroU32;
    use std::num::NonZeroU64;

    use chrono::{Datelike as _, Timelike as _, Utc};
    use sqlx::postgres::PgListener;
    use tracing::Instrument as _;
    use uuid::Uuid;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_dev_fixtures::statements::StatementCapture;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::accounting::{AccountingPeriod, BudgetExhaustionAction, Decimal};
    use wyrd_spec::gateway::CurrencyCode;
    use wyrd_spec::ids::TenantPolicyRevisionId;
    use wyrd_spec::tenant_policy::{
        IngressBudget, StorageCapacityBudget, TenantResourcePolicyV1, UsagePricing,
        UsagePricingDocument,
    };
    use wyrd_sql::queries::tenant_policies::{
        self, IngressBudgetWrite, ResourceWrite, TenantPolicyEntryRow, TenantPolicyRow,
        TenantStorageSummaryRow,
    };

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

    /// Reads `tenant`'s combined policy-and-usage cache entry as replicas see it.
    ///
    /// # Panics
    /// Panics if the `tenant_policy_entries` query fails against the test
    /// database.
    async fn entry(fixture: &PgFixture, tenant: DataTenantId) -> Option<TenantPolicyEntryRow> {
        tenant_policies::tenant_policy_entries(fixture.operator_pool(), &[tenant.as_uuid()])
            .await
            .expect("entry reads")
            .into_iter()
            .next()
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

    async fn seed(fixture: &PgFixture, name: &str) -> DataTenantId {
        let slug = format!("{name}-{}", DataTenantId::new_v7().as_uuid().simple());
        fixture
            .seed_additional_tenant(&slug)
            .await
            .expect("tenant seeds")
    }

    /// Creation writes the default policy row with a UUIDv7 revision and no
    /// measured ingress or storage totals yet.
    ///
    /// # Panics
    /// Panics if starting the Postgres fixture, seeding the tenant, or reading
    /// the policy or combined cache entry fails, or if the created policy
    /// defaults, UUIDv7 revision, `has_budget` flag, or absent initial
    /// measurement assertions fail.
    #[tokio::test]
    async fn tenant_creation_inserts_default_policy_row() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = seed(&fixture, "policy-create").await;

        let row = policy(&fixture, tenant).await;
        assert_eq!(row.resources.0, TenantResourcePolicyV1::default());
        assert_eq!(row.operator_resources.0, TenantResourcePolicyV1::default());
        assert!(
            TenantPolicyRevisionId::new(row.revision).is_ok(),
            "the minted revision is a UUIDv7"
        );
        let loaded = entry(&fixture, tenant).await.expect("entry row");
        assert_eq!(loaded.revision, row.revision);
        assert!(!loaded.has_budget);
        assert!(loaded.ingress_day_measured_at.is_none());
        assert!(loaded.ingress_month_measured_at.is_none());
        assert!(loaded.storage_measured_at.is_none());
    }

    /// Both sources evaluate into one revision: each write preserves the other
    /// source, has_budget covers either, a stale write changes nothing, and a
    /// tenant session cannot change the operator source or another tenant.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, a write or read fails, a write
    /// drops the other source or misreports `has_budget`, a stale write takes
    /// effect, or a tenant session changes the operator source or another
    /// tenant.
    #[tokio::test]
    async fn resource_writes_preserve_sources_and_reject_stale_revisions() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = seed(&fixture, "policy-sources").await;
        let other = seed(&fixture, "policy-other").await;
        let created = policy(&fixture, tenant).await;

        let enabled = write(&fixture, tenant, created.revision, &tracking_budget())
            .await
            .expect("current revision writes");
        assert_ne!(enabled.revision, created.revision);
        let row = entry(&fixture, tenant).await.expect("entry row");
        assert!(row.has_budget, "a tracking budget counts");
        assert_eq!(row.revision, enabled.revision);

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
            entry(&fixture, tenant).await.expect("row").has_budget,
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
        let row = entry(&fixture, tenant).await.expect("row");
        assert!(!row.has_budget, "no source has a budget");
        assert_eq!(row.revision, cleared.revision);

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

    /// A plan change replaces only the plan defaults: the operator override,
    /// the tenant rules and the measured counters stay. A plan budget alone
    /// makes the tenant budgeted, an operator member limit replaces the
    /// plan's in either direction, and a tenant session cannot change the
    /// plan source.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, a write or read fails, a plan
    /// write drops another source, the wrong member limit is effective, or a
    /// tenant session changes the plan source.
    #[tokio::test]
    async fn a_plan_change_preserves_overrides_and_tenant_rules() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = seed(&fixture, "policy-plan").await;
        let created = policy(&fixture, tenant).await;
        let plan = async |expected: Uuid, rules: &TenantResourcePolicyV1| {
            let mut conn = fixture
                .operator_pool()
                .begin_platform_audited()
                .await
                .expect("operator conn");
            let row = tenant_policies::write_resources(
                &mut conn,
                tenant,
                expected,
                ResourceWrite::Plan(rules),
            )
            .await
            .expect("plan write runs")
            .expect("current revision writes");
            conn.commit().await.expect("commit");
            row
        };
        let limit = async || {
            let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT member_limit::bigint FROM wyrd.tenant_policies",
            )
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("limit reads")
        };

        let free = TenantResourcePolicyV1 {
            member_limit: NonZeroU32::new(3),
            ..rejecting_storage()
        };
        let planned = plan(created.revision, &free).await;
        assert!(
            entry(&fixture, tenant).await.expect("row").has_budget,
            "a plan budget alone counts"
        );
        assert_eq!(limit().await, Some(3));

        let raised = write_operator(&fixture, tenant, planned.revision, &members(8))
            .await
            .expect("operator override");
        assert_eq!(raised.plan_resources.0, free, "plan defaults kept");
        assert_eq!(limit().await, Some(8), "the override replaces the default");

        let tightened = write(&fixture, tenant, raised.revision, &members(2))
            .await
            .expect("tenant limit");
        assert_eq!(limit().await, Some(2), "a tighter tenant limit applies");

        let changed = plan(tightened.revision, &members(20)).await;
        assert_eq!(changed.operator_resources.0, members(8), "override kept");
        assert_eq!(changed.resources.0, members(2), "tenant rules kept");

        let untightened = write(
            &fixture,
            tenant,
            changed.revision,
            &TenantResourcePolicyV1::default(),
        )
        .await
        .expect("tenant clears");
        assert_eq!(limit().await, Some(8), "the override outlives the plan");
        write_operator(
            &fixture,
            tenant,
            untightened.revision,
            &TenantResourcePolicyV1::default(),
        )
        .await
        .expect("override removed");
        assert_eq!(limit().await, Some(20), "removal restores the plan default");

        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
        let refused = sqlx::query(
            "UPDATE wyrd.tenant_policies SET plan_resources = '{\"member_limit\": 1000}'",
        )
        .execute(&mut **conn.transaction())
        .await
        .expect_err("a tenant session cannot change plan defaults");
        assert_eq!(
            refused
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::code)
                .as_deref(),
            Some("42501")
        );
    }

    /// Two writers holding the same expected revision: exactly one wins.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, a write fails, or the two writers
    /// do not produce exactly one winner.
    #[tokio::test]
    async fn concurrent_writes_with_one_expected_revision_admit_one() {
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
            entry(&fixture, tenant).await.expect("row").revision,
            winner.revision
        );
    }

    /// The smaller of both sources' member limits refuses one more
    /// non-deleted member; deleted members do not count.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, a write or read fails, the larger
    /// limit applies, or a deleted member counts.
    #[tokio::test]
    async fn member_limit_refuses_the_member_past_the_smaller_limit() {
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
    ///
    /// # Panics
    /// Panics when the fixture cannot start, a write or read fails, pricing
    /// takes effect at another time or keeps two revisions for one month, or a
    /// tenant can write it.
    #[tokio::test]
    async fn pricing_schedules_next_month_and_is_operator_written() {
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
    ///
    /// # Panics
    /// Panics when the fixture cannot start, a write or read fails, a month
    /// reports another revision, or a tenant reads another's pricing.
    #[tokio::test]
    async fn the_report_reads_the_revision_pinned_to_its_month() {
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

    /// The startup capacity pass lists only budgeted tenants with no storage
    /// summary. Its insert writes nothing and hints no replica once the budget
    /// is disabled, claims no reconciled hour, and keeps an existing summary.
    ///
    /// # Panics
    /// Panics when a fixture write or read fails, an unbudgeted or measured
    /// tenant is listed, or the insert writes for a disabled budget, claims
    /// reconciled history or replaces a summary.
    #[tokio::test]
    async fn startup_capacity_measures_only_live_unmeasured_budgets() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let operator = fixture.operator_pool();
        let budgeted = seed(&fixture, "budgeted").await;
        let idle = seed(&fixture, "idle").await;
        let revision = policy(&fixture, budgeted).await.revision;
        let enabled = write(&fixture, budgeted, revision, &rejecting_storage())
            .await
            .expect("budget writes");
        let list = || async {
            tenant_policies::budget_measurement_page(operator, None)
                .await
                .expect("page reads")
                .unmeasured
        };
        let listed = list().await;
        assert!(listed.contains(&budgeted), "{listed:?}");
        assert!(!listed.contains(&idle), "{listed:?}");

        let now = Utc::now();
        let insert = |bytes| async move {
            let summary = TenantStorageSummaryRow {
                data_tenant_id: budgeted.as_uuid(),
                standalone_bytes: bytes,
                bifrost_bytes: 0,
                stored_bytes: bytes,
                measured_at: now,
            };
            tenant_policies::insert_tenant_storage_summary(operator, &summary)
                .await
                .expect("the startup insert runs");
        };
        let stored = || async {
            tenant_policies::read_tenant_storage_summary_operator(operator, budgeted)
                .await
                .expect("summary reads")
        };

        // The budget is disabled between the listing and the insert.
        let disabled = write(
            &fixture,
            budgeted,
            enabled.revision,
            &TenantResourcePolicyV1::default(),
        )
        .await
        .expect("budget disables");
        let mut listener = PgListener::connect_with(&superuser)
            .await
            .expect("listener connects");
        listener
            .listen("wyrd_tenant_policy")
            .await
            .expect("listener subscribes");
        insert(700).await;
        assert_eq!(stored().await, None, "a disabled budget is not measured");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), listener.recv())
                .await
                .is_err(),
            "a disabled budget hints no replica"
        );

        write(&fixture, budgeted, disabled.revision, &rejecting_storage())
            .await
            .expect("budget re-enables");
        insert(900).await;
        insert(1).await;
        let kept = stored().await.expect("the budget is measured");
        assert_eq!(kept.standalone_bytes, 900, "an existing summary is kept");
        let listed = list().await;
        assert!(!listed.contains(&budgeted), "{listed:?}");
    }

    /// A startup page costs one statement for 1 or 50 budgeted tenants, and
    /// past a full page the next one continues without gap or repeat.
    ///
    /// # Panics
    /// Panics when seeding fails, the statement count grows with rows, or a
    /// tenant is missed or listed twice.
    #[tokio::test]
    async fn budget_measurement_pages_are_bounded_and_complete() {
        let capture = StatementCapture::installed(&["budget_measurement"]);
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let page = |after| {
            tenant_policies::budget_measurement_page(fixture.operator_pool(), after)
                .instrument(tracing::info_span!("budget_measurement"))
        };
        let mut tenants: Vec<Uuid> = Vec::new();
        for (total, pages) in [(1, 1), (50, 1), (300, 2)] {
            let added: Vec<Uuid> = sqlx::query_scalar(
                "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
                 SELECT wyrd.uuid_v7(), 'paged-' || g, 'Paged', 'active'
                   FROM generate_series($1::int, $2::int) g
                 RETURNING data_tenant_id",
            )
            .bind(i32::try_from(tenants.len()).expect("count") + 1)
            .bind(total)
            .fetch_all(&superuser)
            .await
            .expect("tenants seed");
            let budgeted = sqlx::query(
                "UPDATE wyrd.tenant_policies
                    SET resources = '{\"object_storage\": {\"bytes\": 1000}}'
                  WHERE data_tenant_id = ANY($1)",
            )
            .bind(&added)
            .execute(&superuser)
            .await
            .expect("budgets seed");
            assert_eq!(budgeted.rows_affected(), added.len() as u64);
            tenants.extend(added);
            tenants.sort_unstable();

            let mut listed = Vec::new();
            let mut after = None;
            loop {
                let read = page(after).await.expect("page reads");
                listed.extend(read.unmeasured.iter().map(DataTenantId::as_uuid));
                after = read.next;
                if after.is_none() {
                    break;
                }
            }
            assert_eq!(listed, tenants, "each tenant lists once, in order");
            let statements = capture.take();
            assert_eq!(statements.len(), pages, "{total} tenants: {statements:?}");
        }
    }

    /// Policy, changed ingress totals, and storage summary updates hint
    /// replicas after commit while unchanged ingress heartbeats stay quiet.
    /// Deleting a tenant cascades all policy and usage rows and hints removal.
    ///
    /// # Panics
    /// Panics if starting the Postgres fixture, connecting or subscribing the
    /// `wyrd_tenant_policy` listener, computing UTC period bounds, writing or
    /// deleting tenant policy, ingress, or storage rows, or reading the
    /// combined cache entry fails; or if any notification payload, quiet
    /// unchanged-heartbeat, cross-server ingress sum, storage summary, or
    /// tenant-deletion cascade assertion fails.
    #[tokio::test]
    async fn changes_notify_and_tenant_deletion_cascades() {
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

        let now = Utc::now();
        let (day_start, _) = AccountingPeriod::CalendarDayUtc
            .bounds(now)
            .expect("day bounds");
        let (month_start, _) = AccountingPeriod::CalendarMonthUtc
            .bounds(now)
            .expect("month bounds");
        let server_a = Uuid::now_v7();
        let server_b = Uuid::now_v7();
        let writes = [
            IngressBudgetWrite {
                data_tenant_id: tenant.as_uuid(),
                period_kind: "calendar_day_utc",
                period_start: day_start,
                bytes: 400,
            },
            IngressBudgetWrite {
                data_tenant_id: tenant.as_uuid(),
                period_kind: "calendar_month_utc",
                period_start: month_start,
                bytes: 400,
            },
        ];
        tenant_policies::sync_tenant_ingress_budget_usage(
            fixture.operator_pool(),
            server_a,
            &writes,
            day_start,
            month_start,
        )
        .await
        .expect("first sync writes");
        assert_eq!(
            listener.recv().await.expect("ingress hint").payload(),
            tenant.as_uuid().to_string()
        );

        // Unchanged bytes on the same server update freshness without re-notifying.
        tenant_policies::sync_tenant_ingress_budget_usage(
            fixture.operator_pool(),
            server_a,
            &writes,
            day_start,
            month_start,
        )
        .await
        .expect("idle sync writes");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), listener.recv())
                .await
                .is_err(),
            "unchanged ingress bytes do not spam notifications"
        );

        // Second server contribution sums in one tenant_policy_entries read.
        tenant_policies::sync_tenant_ingress_budget_usage(
            fixture.operator_pool(),
            server_b,
            &[IngressBudgetWrite {
                data_tenant_id: tenant.as_uuid(),
                period_kind: "calendar_day_utc",
                period_start: day_start,
                bytes: 250,
            }],
            day_start,
            month_start,
        )
        .await
        .expect("second server sync writes");
        assert_eq!(
            listener.recv().await.expect("second server hint").payload(),
            tenant.as_uuid().to_string()
        );

        tenant_policies::upsert_tenant_storage_summary(
            fixture.operator_pool(),
            &TenantStorageSummaryRow {
                data_tenant_id: tenant.as_uuid(),
                standalone_bytes: 900,
                bifrost_bytes: 300,
                stored_bytes: 1_200,
                measured_at: now,
            },
        )
        .await
        .expect("storage summary upserts");
        assert_eq!(
            listener.recv().await.expect("storage hint").payload(),
            tenant.as_uuid().to_string()
        );

        let combined = entry(&fixture, tenant).await.expect("combined entry");
        assert_eq!(combined.ingress_day_bytes, Some(650));
        assert!(combined.ingress_day_measured_at.is_some());
        assert_eq!(combined.ingress_month_bytes, Some(400));
        assert!(combined.ingress_month_measured_at.is_some());
        assert_eq!(combined.storage_standalone_bytes, Some(900));
        assert_eq!(combined.storage_stored_bytes, Some(1_200));
        assert!(combined.storage_measured_at.is_some());

        sqlx::query("DELETE FROM platform.tenants WHERE data_tenant_id = $1")
            .bind(tenant.as_uuid())
            .execute(&superuser)
            .await
            .expect("tenant deletes");
        assert_eq!(
            listener.recv().await.expect("delete hint").payload(),
            tenant.as_uuid().to_string()
        );
        assert!(
            entry(&fixture, tenant).await.is_none(),
            "policy and usage rows cascade"
        );
    }
}
