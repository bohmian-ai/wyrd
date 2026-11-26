mod pg_tests {
    //! PostgreSQL coverage for tenant table-expiration policies.

    use chrono::{DateTime, Months, TimeDelta, Utc};
    use vala_sql::queries::forge_catalog_operator::{
        expiration_cutoff_for_operator, list_expiration_candidates_for_operator,
    };
    use vala_sql::queries::olap_catalog::upsert_table;
    use vala_sql::queries::table_expiration::{
        clear, earliest_cutoff, get_registered, list_registered, put,
    };
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::Attribution;
    use wyrd_spec::vala::expiration::ExpirationHorizon;
    use wyrd_sql::TenantConn;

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
        let listed = list_registered(&mut a).await.expect("list a");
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
        clear(&mut a, "bifrost.datasets.events")
            .await
            .expect("clear");
        a.commit().await.expect("commit clear");
        assert!(
            list_expiration_candidates_for_operator(fixture.operator_pool(), &[])
                .await
                .expect("operator candidates after clear")
                .is_empty()
        );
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
