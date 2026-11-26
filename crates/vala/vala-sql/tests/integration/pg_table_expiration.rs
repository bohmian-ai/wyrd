mod pg_tests {
    //! PostgreSQL coverage for tenant table-expiration policies.

    use chrono::{DateTime, Months, TimeDelta, Utc};
    use vala_sql::queries::forge_catalog_operator::{
        expiration_cutoff_for_operator, list_expiration_candidates_for_operator,
    };
    use vala_sql::queries::olap_catalog::upsert_table;
    use vala_sql::queries::table_expiration::{
        clear, earliest_cutoff, get_registered, list_expirable_page, put,
    };
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::Attribution;
    use wyrd_spec::vala::expiration::ExpirationHorizon;
    use wyrd_sql::TenantConn;

    use crate::pg_scribe_batch_commits::pg_tests::StatementLog;

    /// The caller-registered namespace prefix every dataset name starts with.
    const DATASETS: &str = "bifrost.datasets.";

    /// Registers `fqn` for `tenant` with the default hourly layout.
    async fn register(fixture: &PgFixture, tenant: DataTenantId, uid: u8, fqn: &str) {
        let mut conn = TenantConn::acquire(fixture.app_pool(), tenant)
            .await
            .expect("tenant connection");
        upsert_table(
            &mut conn,
            &[uid; 16],
            fqn,
            &[7_u8; 32],
            &serde_json::json!({
                "partition_granularity": "hour",
                "time_column": "wyrd_ingested_at",
                "sort_keys": [],
                "bloom_columns": []
            }),
            Attribution::unresolved(),
        )
        .await
        .expect("registration");
        conn.commit().await.expect("commit registration");
    }

    /// A stored policy is durable, tenant-qualified, only for a registered
    /// table, invisible and unwritable to another tenant, and listed for
    /// Forge with tables whose declared horizon needs no row.
    ///
    /// # Panics
    ///
    /// Panics when a policy leaks across tenants, a write reaches an
    /// unregistered or foreign table, or the operator listing differs.
    #[tokio::test]
    async fn policies_are_tenant_scoped_and_listed_for_forge() {
        let fixture = PgFixture::start().await.expect("fixture");
        let tenant_a = DataTenantId::new_v7();
        let tenant_b = DataTenantId::new_v7();
        for tenant in [tenant_a, tenant_b] {
            fixture
                .seed_additional_tenant_with_uuid(
                    tenant,
                    &format!("t-{}", tenant.as_uuid().simple()),
                )
                .await
                .expect("seed tenant");
        }
        register(&fixture, tenant_a, 1, "bifrost.datasets.events").await;
        register(&fixture, tenant_a, 2, "bifrost.datasets.kept").await;
        register(&fixture, tenant_b, 3, "bifrost.datasets.events").await;

        let mut a = TenantConn::acquire(fixture.app_pool(), tenant_a)
            .await
            .expect("a");
        let stored = put(
            &mut a,
            "bifrost.datasets.events",
            ExpirationHorizon::days(30),
        )
        .await
        .expect("put")
        .expect("registered table accepts a policy");
        assert_eq!(stored.horizon, ExpirationHorizon::days(30));
        assert!(
            put(
                &mut a,
                "bifrost.datasets.unregistered",
                ExpirationHorizon::days(1)
            )
            .await
            .expect("put unregistered")
            .is_none(),
            "an unregistered table stores nothing"
        );
        a.commit().await.expect("commit a");

        let mut a = TenantConn::acquire(fixture.app_pool(), tenant_a)
            .await
            .expect("a");
        let listed = list_expirable_page(&mut a, &[], DATASETS, "", 10)
            .await
            .expect("list a");
        assert_eq!(
            listed
                .iter()
                .map(|row| (row.fqn.as_str(), row.policy.as_ref().map(|p| p.horizon)))
                .collect::<Vec<_>>(),
            vec![
                ("bifrost.datasets.events", Some(ExpirationHorizon::days(30))),
                ("bifrost.datasets.kept", None),
            ]
        );
        assert!(
            get_registered(&mut a, "bifrost.datasets.unregistered")
                .await
                .expect("get")
                .is_none()
        );
        a.commit().await.expect("commit a read");

        let mut b = TenantConn::acquire(fixture.app_pool(), tenant_b)
            .await
            .expect("b");
        let seen = get_registered(&mut b, "bifrost.datasets.events")
            .await
            .expect("get b")
            .expect("b registered its own events");
        assert_eq!(seen.policy, None, "tenant B never sees tenant A's policy");
        let raw: i64 = sqlx::query_scalar("SELECT count(*) FROM vala.table_expiration_policies")
            .fetch_one(&mut **b.transaction())
            .await
            .expect("raw count");
        assert_eq!(raw, 0, "RLS hides every other tenant's row");
        let foreign = sqlx::query(
            "INSERT INTO vala.table_expiration_policies (data_tenant_id, fqn, horizon_amount, horizon_unit) VALUES ($1, 'bifrost.datasets.events', 1, 'days')",
        )
        .bind(tenant_a.as_uuid())
        .execute(&mut **b.transaction())
        .await;
        assert!(foreign.is_err(), "RLS refuses a write into another tenant");
        drop(b);

        let candidates = list_expiration_candidates_for_operator(
            fixture.operator_pool(),
            &["bifrost.datasets.kept".to_owned()],
        )
        .await
        .expect("operator candidates");
        let mut seen = candidates
            .iter()
            .map(|row| (row.data_tenant_id, row.fqn.as_str(), row.stored))
            .collect::<Vec<_>>();
        seen.sort_by_key(|row| (row.0, row.1));
        let mut expected = vec![
            (
                tenant_a,
                "bifrost.datasets.events",
                Some(ExpirationHorizon::days(30)),
            ),
            (tenant_a, "bifrost.datasets.kept", None),
        ];
        expected.sort_by_key(|row| (row.0, row.1));
        assert_eq!(seen, expected);

        let mut a = TenantConn::acquire(fixture.app_pool(), tenant_a)
            .await
            .expect("a");
        assert!(
            clear(&mut a, "bifrost.datasets.events")
                .await
                .expect("clear")
        );
        a.commit().await.expect("commit clear");
        assert!(
            list_expiration_candidates_for_operator(fixture.operator_pool(), &[])
                .await
                .expect("operator candidates after clear")
                .is_empty()
        );
    }

    /// Seeds one tenant with a fresh id and returns it.
    async fn tenant(fixture: &PgFixture) -> DataTenantId {
        let tenant = DataTenantId::new_v7();
        fixture
            .seed_additional_tenant_with_uuid(tenant, &format!("t-{}", tenant.as_uuid().simple()))
            .await
            .expect("seed tenant");
        tenant
    }

    /// The listing pages through only the tenant's active eligible tables in
    /// name order, one statement and at most `limit` rows per page, with
    /// eligibility applied before the limit: retained built-ins, inactive
    /// registrations and another tenant's tables never fill a page.
    ///
    /// # Panics
    ///
    /// Panics when a page exceeds its limit, costs more than one statement,
    /// skips or repeats a table, or lists an ineligible one.
    #[tokio::test]
    async fn expirable_tables_page_in_one_bounded_statement() {
        let fixture = PgFixture::start().await.expect("fixture");
        let (mine, other) = (tenant(&fixture).await, tenant(&fixture).await);
        let names = (0..7_u8)
            .map(|index| format!("bifrost.datasets.d{index}"))
            .collect::<Vec<_>>();
        for (uid, fqn) in names.iter().enumerate() {
            register(&fixture, mine, u8::try_from(uid).expect("uid") + 1, fqn).await;
        }
        register(&fixture, mine, 20, "bifrost.datasets.d3_gone").await;
        register(&fixture, mine, 21, "bifrost.audit.usage_hourly").await;
        register(&fixture, mine, 22, "bifrost.traces.spans").await;
        register(&fixture, other, 30, "bifrost.datasets.d35").await;
        let mut conn = TenantConn::acquire(fixture.app_pool(), mine)
            .await
            .expect("tenant connection");
        sqlx::query(
            "UPDATE vala.bifrost_tables SET status = 'deprecated' WHERE fqn = 'bifrost.datasets.d3_gone'",
        )
        .execute(&mut **conn.transaction())
        .await
        .expect("deprecate one registration");
        conn.commit().await.expect("commit deprecation");

        let builtins = ["bifrost.audit.usage_hourly".to_owned()];
        let mut seen = Vec::new();
        let mut after = String::new();
        loop {
            let mut conn = TenantConn::acquire(fixture.app_pool(), mine)
                .await
                .expect("tenant connection");
            let (page, log) = StatementLog::capture(list_expirable_page(
                &mut conn, &builtins, DATASETS, &after, 3,
            ))
            .await;
            let page = page.expect("page");
            assert_eq!(log.count(""), 1, "one statement per page");
            assert!(page.len() <= 3, "a page holds at most its limit");
            seen.extend(page.iter().map(|row| row.fqn.clone()));
            match page.last() {
                Some(last) if page.len() == 3 => after.clone_from(&last.fqn),
                _ => break,
            }
        }
        let mut expected = vec!["bifrost.audit.usage_hourly".to_owned()];
        expected.extend(names);
        assert_eq!(
            seen, expected,
            "each eligible active table once, in name order"
        );
    }

    /// Set and clear each cost one statement that also checks the table's
    /// active registration, so an unregistered or another tenant's table
    /// changes nothing and a registered table with no policy still clears.
    ///
    /// # Panics
    ///
    /// Panics when a write costs more than one statement or reaches a table
    /// the tenant has not actively registered.
    #[tokio::test]
    async fn writes_check_the_registration_in_their_one_statement() {
        let fixture = PgFixture::start().await.expect("fixture");
        let (mine, other) = (tenant(&fixture).await, tenant(&fixture).await);
        register(&fixture, mine, 1, "bifrost.datasets.events").await;
        register(&fixture, other, 2, "bifrost.datasets.theirs").await;
        let mut conn = TenantConn::acquire(fixture.app_pool(), mine)
            .await
            .expect("tenant connection");
        for horizon in [ExpirationHorizon::days(30), ExpirationHorizon::months(2)] {
            let (stored, log) =
                StatementLog::capture(put(&mut conn, "bifrost.datasets.events", horizon)).await;
            assert_eq!(
                stored.expect("put").map(|policy| policy.horizon),
                Some(horizon)
            );
            assert_eq!(log.count(""), 1, "set and overwrite are one statement");
        }
        for unregistered in ["bifrost.datasets.missing", "bifrost.datasets.theirs"] {
            let (stored, log) =
                StatementLog::capture(put(&mut conn, unregistered, ExpirationHorizon::days(1)))
                    .await;
            assert_eq!(stored.expect("put"), None, "{unregistered} stores nothing");
            assert_eq!(log.count(""), 1);
            let (cleared, log) = StatementLog::capture(clear(&mut conn, unregistered)).await;
            assert!(!cleared.expect("clear"), "{unregistered} is not found");
            assert_eq!(log.count(""), 1);
        }
        for _ in 0..2 {
            let (cleared, log) =
                StatementLog::capture(clear(&mut conn, "bifrost.datasets.events")).await;
            assert!(
                cleared.expect("clear"),
                "a registered table clears, policy or not"
            );
            assert_eq!(
                log.count(""),
                1,
                "clear and repeated clear are one statement"
            );
        }
        let left = get_registered(&mut conn, "bifrost.datasets.events")
            .await
            .expect("read back")
            .expect("registered");
        assert_eq!(left.policy, None);
        conn.commit().await.expect("commit");
    }

    /// A write racing an uncommitted status change that holds the
    /// registration row lock stores nothing once that change deactivates the
    /// table, whether the write waited on the lock or arrived after it.
    ///
    /// # Panics
    ///
    /// Panics when a policy is created for a table deactivated before the
    /// write could lock it.
    #[tokio::test]
    async fn a_write_cannot_outlive_a_concurrent_deactivation() {
        let fixture = PgFixture::start().await.expect("fixture");
        let mine = tenant(&fixture).await;
        register(&fixture, mine, 1, "bifrost.datasets.events").await;
        let mut deactivating = TenantConn::acquire(fixture.app_pool(), mine)
            .await
            .expect("tenant connection");
        sqlx::query(
            "UPDATE vala.bifrost_tables SET status = 'quarantined' WHERE fqn = 'bifrost.datasets.events'",
        )
        .execute(&mut **deactivating.transaction())
        .await
        .expect("deactivate, holding the row lock");
        let mut writer = TenantConn::acquire(fixture.app_pool(), mine)
            .await
            .expect("tenant connection");
        let (stored, committed) = tokio::join!(
            put(
                &mut writer,
                "bifrost.datasets.events",
                ExpirationHorizon::days(7)
            ),
            deactivating.commit()
        );
        committed.expect("commit deactivation");
        assert_eq!(
            stored.expect("put"),
            None,
            "a deactivated table takes no policy"
        );
        assert!(
            !clear(&mut writer, "bifrost.datasets.events")
                .await
                .expect("clear")
        );
        writer.commit().await.expect("commit");
    }

    /// Reads `PostgreSQL`'s `statement_timestamp()`.
    async fn database_now(fixture: &PgFixture) -> DateTime<Utc> {
        sqlx::query_scalar("SELECT statement_timestamp()")
            .fetch_one(fixture.operator_pool().pool())
            .await
            .expect("database time")
    }

    /// The cutoff is the earliest one the horizons reach back to from
    /// database time, through both the operator and the tenant path: days
    /// are exact days, months are calendar months, and no horizon is no
    /// cutoff.
    ///
    /// # Panics
    ///
    /// Panics when a cutoff is not derived from `statement_timestamp()` or is
    /// not the earliest of the horizons.
    #[tokio::test]
    async fn cutoffs_are_derived_from_database_time() {
        let fixture = PgFixture::start().await.expect("fixture");
        let tenant = DataTenantId::new_v7();
        fixture
            .seed_additional_tenant_with_uuid(tenant, &format!("t-{}", tenant.as_uuid().simple()))
            .await
            .expect("seed tenant");
        let operator = fixture.operator_pool();
        let horizons = [ExpirationHorizon::days(30), ExpirationHorizon::months(2)];

        let before = database_now(&fixture).await;
        let days = expiration_cutoff_for_operator(operator, &horizons[..1])
            .await
            .expect("days cutoff")
            .expect("one horizon");
        let months = expiration_cutoff_for_operator(operator, &horizons[1..])
            .await
            .expect("months cutoff")
            .expect("one horizon");
        let earliest = expiration_cutoff_for_operator(operator, &horizons)
            .await
            .expect("earliest cutoff")
            .expect("two horizons");
        let mut conn = TenantConn::acquire(fixture.app_pool(), tenant)
            .await
            .expect("tenant connection");
        let tenant_days = earliest_cutoff(&mut conn, &horizons[..1])
            .await
            .expect("tenant cutoff")
            .expect("one horizon");
        let tenant_none = earliest_cutoff(&mut conn, &[])
            .await
            .expect("tenant empty cutoff");
        drop(conn);
        let after = database_now(&fixture).await;

        let within = |cutoff: DateTime<Utc>, back: &dyn Fn(DateTime<Utc>) -> DateTime<Utc>| {
            back(before) <= cutoff && cutoff <= back(after)
        };
        let thirty_days = |at: DateTime<Utc>| at - TimeDelta::days(30);
        let two_months = |at: DateTime<Utc>| at.checked_sub_months(Months::new(2)).expect("month");
        assert!(
            within(days, &thirty_days),
            "{days} is 30 days before database time"
        );
        assert!(
            within(tenant_days, &thirty_days),
            "{tenant_days} on the tenant path"
        );
        assert!(
            within(months, &two_months),
            "{months} is two calendar months back"
        );
        assert!(
            within(earliest, &two_months),
            "{earliest} is the earlier, two-month cutoff"
        );
        assert_eq!(tenant_none, None);
        assert_eq!(
            expiration_cutoff_for_operator(operator, &[])
                .await
                .expect("empty cutoff"),
            None
        );
    }
}
