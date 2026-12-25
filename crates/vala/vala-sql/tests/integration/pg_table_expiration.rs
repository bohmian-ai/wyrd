mod pg_tests {
    //! PostgreSQL coverage for tenant table-expiration policies.

    use chrono::{DateTime, Months, TimeDelta, Utc};
    use uuid::Uuid;
    use vala_sql::queries::forge_catalog_operator::{
        expiration_cutoff_for_operator, list_expiration_candidates_for_operator,
    };
    use vala_sql::queries::olap_catalog::upsert_table;
    use vala_sql::queries::table_expiration::{
        clear, cutoff, get_registered, list_expirable_page, operator_retention, put,
        put_tenant_default, replace_operator_retention, stored_retention, tenant_default,
        tenant_rules,
    };
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::Attribution;
    use wyrd_spec::vala::expiration::{ExpirationBounds, ExpirationHorizon, TenantRetention};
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
        let (stored, _) = put(
            &mut a,
            "bifrost.datasets.events",
            Some(ExpirationHorizon::days(30)),
        )
        .await
        .expect("put")
        .expect("registered table accepts a policy");
        assert_eq!(stored.horizon, Some(ExpirationHorizon::days(30)));
        assert!(
            put(
                &mut a,
                "bifrost.datasets.unregistered",
                Some(ExpirationHorizon::days(1))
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
                (
                    "bifrost.datasets.events",
                    Some(Some(ExpirationHorizon::days(30)))
                ),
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
                TenantRetention {
                    rule: Some(Some(ExpirationHorizon::days(30))),
                    default: None,
                    ..TenantRetention::default()
                },
            ),
            (
                tenant_a,
                "bifrost.datasets.kept",
                TenantRetention::default(),
            ),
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
                .is_some()
        );
        a.commit().await.expect("commit clear");
        assert!(
            list_expiration_candidates_for_operator(fixture.operator_pool(), &[])
                .await
                .expect("operator candidates after clear")
                .is_empty()
        );
    }

    /// An explicit retain stays distinct from an absent rule; the tenant
    /// default is tenant-scoped, one statement to write or read with a rule,
    /// and while stored lists every active table of that tenant for Forge.
    ///
    /// # Panics
    ///
    /// Panics when a retain inherits the default, a default leaks across
    /// tenants, a read or write costs more than one statement, or the Forge
    /// listing misses a table the default governs.
    #[tokio::test]
    async fn explicit_retain_and_tenant_default_resolve_for_forge() {
        let fixture = PgFixture::start().await.expect("fixture");
        let (mine, other) = (tenant(&fixture).await, tenant(&fixture).await);
        register(&fixture, mine, 1, "bifrost.datasets.events").await;
        register(&fixture, mine, 2, "bifrost.datasets.kept").await;
        register(&fixture, other, 3, "bifrost.datasets.events").await;
        let ninety = ExpirationHorizon::days(90);

        let mut conn = TenantConn::acquire(fixture.app_pool(), mine)
            .await
            .expect("tenant connection");
        let (written, log) =
            StatementLog::capture(put_tenant_default(&mut conn, Some(ninety))).await;
        written.expect("store the default");
        assert_eq!(log.count(""), 1, "a default write is one statement");
        put(&mut conn, "bifrost.datasets.kept", None)
            .await
            .expect("put")
            .expect("an explicit retain is stored");
        conn.commit().await.expect("commit");

        let mut conn = TenantConn::acquire(fixture.app_pool(), mine)
            .await
            .expect("tenant connection");
        let (kept, log) =
            StatementLog::capture(stored_retention(&mut conn, "bifrost.datasets.kept")).await;
        assert_eq!(
            kept.expect("read"),
            TenantRetention {
                rule: Some(None),
                default: Some(ninety),
                ..TenantRetention::default()
            }
        );
        assert_eq!(log.count(""), 1, "a rule and default read is one statement");
        assert_eq!(
            stored_retention(&mut conn, "bifrost.datasets.events")
                .await
                .expect("read"),
            TenantRetention {
                rule: None,
                default: Some(ninety),
                ..TenantRetention::default()
            }
        );
        assert_eq!(
            tenant_rules(&mut conn).await.expect("rules"),
            vec![("bifrost.datasets.kept".to_owned(), None)]
        );
        conn.commit().await.expect("commit");

        let mut theirs = TenantConn::acquire(fixture.app_pool(), other)
            .await
            .expect("tenant connection");
        assert_eq!(
            tenant_default(&mut theirs).await.expect("read"),
            None,
            "another tenant never sees this default"
        );
        drop(theirs);

        let listed =
            |candidates: Vec<vala_sql::queries::forge_catalog_operator::ExpirationCandidate>| {
                candidates
                    .into_iter()
                    .map(|row| (row.data_tenant_id, row.fqn, row.stored))
                    .collect::<Vec<_>>()
            };
        assert_eq!(
            listed(
                list_expiration_candidates_for_operator(fixture.operator_pool(), &[])
                    .await
                    .expect("candidates")
            ),
            vec![
                (
                    mine,
                    "bifrost.datasets.events".to_owned(),
                    TenantRetention {
                        rule: None,
                        default: Some(ninety),
                        ..TenantRetention::default()
                    },
                ),
                (
                    mine,
                    "bifrost.datasets.kept".to_owned(),
                    TenantRetention {
                        rule: Some(None),
                        default: Some(ninety),
                        ..TenantRetention::default()
                    },
                ),
            ]
        );

        let mut conn = TenantConn::acquire(fixture.app_pool(), mine)
            .await
            .expect("tenant connection");
        put_tenant_default(&mut conn, None)
            .await
            .expect("remove the default");
        assert_eq!(tenant_default(&mut conn).await.expect("read"), None);
        conn.commit().await.expect("commit");
        assert_eq!(
            listed(
                list_expiration_candidates_for_operator(fixture.operator_pool(), &[])
                    .await
                    .expect("candidates")
            ),
            vec![(
                mine,
                "bifrost.datasets.kept".to_owned(),
                TenantRetention {
                    rule: Some(None),
                    default: None,
                    ..TenantRetention::default()
                },
            )],
            "without a default only the stored rule remains listed"
        );
    }

    /// The operator's ceilings are written only in an operator session, in
    /// one statement, may name unregistered tables, are read by their tenant
    /// alone, join every table's stored retention, and while a default is
    /// stored list every active table of that tenant for Forge.
    ///
    /// # Panics
    ///
    /// Panics when a tenant session writes a ceiling, a ceiling leaks across
    /// tenants, a read or write costs more than one statement, or a read or
    /// the Forge listing misses a ceiling.
    #[tokio::test]
    async fn operator_ceilings_are_operator_written_and_join_every_read() {
        let fixture = PgFixture::start().await.expect("fixture");
        let (mine, other) = (tenant(&fixture).await, tenant(&fixture).await);
        register(&fixture, mine, 1, "bifrost.datasets.events").await;
        register(&fixture, mine, 2, "bifrost.datasets.kept").await;
        let (sixty, seven) = (ExpirationHorizon::days(60), ExpirationHorizon::days(7));
        let rules = vec![
            ("bifrost.datasets.future".to_owned(), Some(seven)),
            ("bifrost.datasets.kept".to_owned(), None),
        ];

        let mut conn = TenantConn::acquire(fixture.app_pool(), mine)
            .await
            .expect("tenant connection");
        assert!(
            replace_operator_retention(&mut conn, mine, Some(sixty), &rules)
                .await
                .is_err(),
            "a tenant session cannot write its operator's ceilings"
        );
        drop(conn);

        let mut operator = fixture
            .operator_pool()
            .begin_platform_audited()
            .await
            .expect("operator transaction");
        let (written, log) = StatementLog::capture(replace_operator_retention(
            &mut operator,
            mine,
            Some(sixty),
            &rules,
        ))
        .await;
        written.expect("operator writes ceilings");
        assert_eq!(log.count(""), 1, "a ceiling write is one statement");
        operator.commit().await.expect("commit");

        let mut conn = TenantConn::acquire(fixture.app_pool(), mine)
            .await
            .expect("tenant connection");
        let (read, log) = StatementLog::capture(operator_retention(&mut conn, mine)).await;
        let (revision, ceilings) = read.expect("read");
        assert_eq!(ceilings, (Some(sixty), rules.clone()));
        let effective: uuid::Uuid = sqlx::query_scalar(
            "SELECT revision FROM wyrd.tenant_policies WHERE data_tenant_id = $1",
        )
        .bind(mine.as_uuid())
        .fetch_one(fixture.operator_pool().pool())
        .await
        .expect("policy revision");
        assert_eq!(revision, Some(effective), "ceilings name their revision");
        assert_eq!(log.count(""), 1, "a ceiling read is one statement");
        assert_eq!(
            stored_retention(&mut conn, "bifrost.datasets.events")
                .await
                .expect("read"),
            TenantRetention {
                operator_default: Some(sixty),
                ..TenantRetention::default()
            }
        );
        assert_eq!(
            get_registered(&mut conn, "bifrost.datasets.kept")
                .await
                .expect("get")
                .expect("registered")
                .inherited,
            TenantRetention {
                operator_rule: Some(None),
                operator_default: Some(sixty),
                ..TenantRetention::default()
            }
        );
        conn.commit().await.expect("commit");

        let mut theirs = TenantConn::acquire(fixture.app_pool(), other)
            .await
            .expect("tenant connection");
        assert_eq!(
            operator_retention(&mut theirs, mine).await.expect("read"),
            (None, (None, Vec::new())),
            "RLS hides another tenant's ceilings and revision"
        );
        drop(theirs);

        let listed = list_expiration_candidates_for_operator(fixture.operator_pool(), &[])
            .await
            .expect("candidates")
            .into_iter()
            .map(|row| row.fqn)
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            vec!["bifrost.datasets.events", "bifrost.datasets.kept"],
            "an operator default lists every active table of its tenant"
        );

        let mut operator = fixture
            .operator_pool()
            .begin_platform_audited()
            .await
            .expect("operator transaction");
        replace_operator_retention(&mut operator, mine, None, &[])
            .await
            .expect("clear ceilings");
        assert_eq!(
            operator_retention(&mut operator, mine)
                .await
                .expect("read")
                .1,
            (None, Vec::new())
        );
        sqlx::query(
            "UPDATE wyrd.tenant_policies
                SET plan_resources = '{\"default_retention\": {\"amount\": 30, \"unit\": \"days\"}}'
              WHERE data_tenant_id = $1",
        )
        .bind(mine.as_uuid())
        .execute(&mut **operator.transaction())
        .await
        .expect("a plan with a default retention");
        operator.commit().await.expect("commit");

        let mut conn = TenantConn::acquire(fixture.app_pool(), mine)
            .await
            .expect("tenant connection");
        assert_eq!(
            stored_retention(&mut conn, "bifrost.datasets.events")
                .await
                .expect("read")
                .operator_default,
            Some(ExpirationHorizon::days(30)),
            "the plan's default applies once the operator sets none"
        );
        drop(conn);
        let listed = list_expiration_candidates_for_operator(fixture.operator_pool(), &[])
            .await
            .expect("candidates");
        assert_eq!(listed.len(), 2, "and expiration maintenance finds it");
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
        for horizon in [
            Some(ExpirationHorizon::days(30)),
            Some(ExpirationHorizon::months(2)),
            None,
        ] {
            let (stored, log) =
                StatementLog::capture(put(&mut conn, "bifrost.datasets.events", horizon)).await;
            let (policy, inherited) = stored.expect("put").expect("registered");
            assert_eq!(policy.horizon, horizon);
            assert_eq!(
                inherited,
                stored_retention(&mut conn, "bifrost.datasets.events")
                    .await
                    .expect("read back"),
                "the write returns the stored rule and what it inherits"
            );
            assert_eq!(
                log.count(""),
                1,
                "set, overwrite and explicit retain are one statement"
            );
        }
        for unregistered in ["bifrost.datasets.missing", "bifrost.datasets.theirs"] {
            let (stored, log) = StatementLog::capture(put(
                &mut conn,
                unregistered,
                Some(ExpirationHorizon::days(1)),
            ))
            .await;
            assert_eq!(stored.expect("put"), None, "{unregistered} stores nothing");
            assert_eq!(log.count(""), 1);
            let (cleared, log) = StatementLog::capture(clear(&mut conn, unregistered)).await;
            assert!(
                cleared.expect("clear").is_none(),
                "{unregistered} is not found"
            );
            assert_eq!(log.count(""), 1);
        }
        for _ in 0..2 {
            let (cleared, log) =
                StatementLog::capture(clear(&mut conn, "bifrost.datasets.events")).await;
            assert_eq!(
                cleared.expect("clear"),
                Some(
                    stored_retention(&mut conn, "bifrost.datasets.events")
                        .await
                        .expect("read back")
                ),
                "a registered table clears, policy or not, returning what it inherits"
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
                Some(ExpirationHorizon::days(7))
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
            clear(&mut writer, "bifrost.datasets.events")
                .await
                .expect("clear")
                .is_none()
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

    /// The cutoff of a set of bounds is derived from database time through
    /// both the operator and the tenant path: days are exact days, months are
    /// calendar months, the shortest ceiling wins, a minimum moves it back,
    /// and no ceiling is no cutoff even with a minimum.
    ///
    /// # Panics
    ///
    /// Panics when a cutoff is not derived from `statement_timestamp()` or
    /// does not combine ceilings and minimum as `ExpirationBounds` defines.
    #[tokio::test]
    async fn cutoffs_are_derived_from_database_time() {
        let fixture = PgFixture::start().await.expect("fixture");
        let tenant = tenant(&fixture).await;
        let operator = fixture.operator_pool();
        let (days, months) = (ExpirationHorizon::days(30), ExpirationHorizon::months(2));
        let bounds = |ceilings: &[ExpirationHorizon], minimum| ExpirationBounds {
            ceilings: ceilings.to_vec(),
            minimum,
        };
        let at = |bounds: ExpirationBounds| async move {
            expiration_cutoff_for_operator(operator, &bounds)
                .await
                .expect("operator cutoff")
        };

        let before = database_now(&fixture).await;
        let thirty = at(bounds(&[days], None)).await.expect("one ceiling");
        let two = at(bounds(&[months], None)).await.expect("one ceiling");
        let shortest = at(bounds(&[months, days], None))
            .await
            .expect("two ceilings");
        let clamped = at(bounds(&[days], Some(months))).await.expect("clamped");
        let mut conn = TenantConn::acquire(fixture.app_pool(), tenant)
            .await
            .expect("tenant connection");
        let tenant_thirty = cutoff(&mut conn, &bounds(&[days], None))
            .await
            .expect("tenant cutoff")
            .expect("one ceiling");
        let tenant_none = cutoff(&mut conn, &ExpirationBounds::default())
            .await
            .expect("tenant empty cutoff");
        drop(conn);
        let after = database_now(&fixture).await;

        let within = |cutoff: DateTime<Utc>, back: &dyn Fn(DateTime<Utc>) -> DateTime<Utc>| {
            back(before) <= cutoff && cutoff <= back(after)
        };
        let thirty_days = |at: DateTime<Utc>| at - TimeDelta::days(30);
        let two_months = |at: DateTime<Utc>| at.checked_sub_months(Months::new(2)).expect("month");
        assert!(within(thirty, &thirty_days), "{thirty} is 30 days back");
        assert!(
            within(tenant_thirty, &thirty_days),
            "{tenant_thirty} on the tenant path"
        );
        assert!(
            within(two, &two_months),
            "{two} is two calendar months back"
        );
        assert!(
            within(shortest, &thirty_days),
            "{shortest} is the shorter ceiling's, later cutoff"
        );
        assert!(within(clamped, &two_months), "{clamped} keeps the minimum");
        assert_eq!(tenant_none, None);
        assert_eq!(
            at(bounds(&[], Some(months))).await,
            None,
            "a minimum alone retains"
        );
    }

    /// The tenant's retention reads seek their tables by key, and its rule
    /// listing can be read in key order, without a sort or a full scan.
    ///
    /// # Panics
    /// Panics when the fixture or `EXPLAIN` fails, or a plan scans or sorts.
    #[tokio::test]
    async fn retention_reads_seek_by_key_without_sorting() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let tenant = fixture.data_tenant_id().as_uuid();
        let mut conn = fixture.tenant_conn().await.expect("tenant conn");
        sqlx::query("SET LOCAL enable_seqscan = off")
            .execute(&mut **conn.transaction())
            .await
            .expect("disable sequential scans");
        let (stored, stored_log) =
            StatementLog::capture(stored_retention(&mut conn, "bifrost.events")).await;
        stored.expect("stored retention reads");
        let (rules, rules_log) = StatementLog::capture(tenant_rules(&mut conn)).await;
        rules.expect("tenant rules read");
        for (log, fqn) in [(stored_log, Some("bifrost.events")), (rules_log, None)] {
            let explain = format!("EXPLAIN {}", log.only_statement());
            let mut query = sqlx::query_scalar(sqlx::AssertSqlSafe(explain)).bind(tenant);
            if let Some(fqn) = fqn {
                query = query.bind(fqn);
            }
            let plan: Vec<String> = query
                .fetch_all(&mut **conn.transaction())
                .await
                .expect("plan");
            let plan = plan.join("\n");
            assert!(
                !plan.contains("Seq Scan") && !plan.contains("Sort"),
                "keyed read without scan or sort: {plan}"
            );
        }
    }

    /// With 2,000 tenants' policies, defaults and ten rules each, and the
    /// planner's own settings, the operator listing seeks every table through
    /// its key, without a full scan or a sort, on the operator transaction
    /// that runs it.
    ///
    /// # Panics
    /// Panics when the fixture, seed or `EXPLAIN` fails, or the plan misses an
    /// index, scans or sorts.
    #[tokio::test]
    async fn the_operator_listing_seeks_by_key_among_many_tenants() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let mut seed = superuser.begin().await.expect("seed begins");
        sqlx::query("SET LOCAL app.operator = 'on'")
            .execute(&mut *seed)
            .await
            .expect("operator session");
        // Creating a tenant creates its policy row.
        let tenants: Vec<Uuid> = sqlx::query_scalar(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
             SELECT wyrd.uuid_v7(), 'plan-' || g, 'Plan', 'active' FROM generate_series(1, 2000) g
             RETURNING data_tenant_id",
        )
        .fetch_all(&mut *seed)
        .await
        .expect("tenants seed");
        sqlx::query(
            "INSERT INTO vala.operator_expiration_defaults (data_tenant_id, horizon_amount, horizon_unit)
             SELECT t, 90, 'days' FROM unnest($1::uuid[]) t",
        )
        .bind(&tenants)
        .execute(&mut *seed)
        .await
        .expect("defaults seed");
        sqlx::query(
            "INSERT INTO vala.operator_expiration_rules (data_tenant_id, fqn, horizon_amount, horizon_unit)
             SELECT t, 'bifrost.datasets.rule_' || g, 30, 'days'
               FROM unnest($1::uuid[]) t, generate_series(1, 10) g",
        )
        .bind(&tenants)
        .execute(&mut *seed)
        .await
        .expect("rules seed");
        seed.commit().await.expect("seed commits");
        sqlx::query(
            "ANALYZE wyrd.tenant_policies, vala.operator_expiration_defaults,
                     vala.operator_expiration_rules",
        )
        .execute(&superuser)
        .await
        .expect("analyzes");

        let mut conn = fixture
            .operator_pool()
            .begin_platform_audited()
            .await
            .expect("operator conn");
        let listed = DataTenantId::new(tenants[17]).expect("tenant id");
        let (retention, log) = StatementLog::capture(operator_retention(&mut conn, listed)).await;
        let (_, (_, rules)) = retention.expect("operator retention reads");
        assert_eq!(rules.len(), 10, "the operator transaction sees the rules");
        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "EXPLAIN {}",
            log.only_statement()
        )))
        .bind(tenants[17])
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("plan");
        let plan = plan.join("\n");
        for index in [
            "tenant_policies_pkey",
            "operator_expiration_defaults_pkey",
            "operator_expiration_rules_pkey",
        ] {
            assert!(plan.contains(index), "the listing seeks {index}: {plan}");
        }
        assert!(
            !plan.contains("Seq Scan") && !plan.contains("Sort"),
            "keyed read without scan or sort: {plan}"
        );
    }
}
