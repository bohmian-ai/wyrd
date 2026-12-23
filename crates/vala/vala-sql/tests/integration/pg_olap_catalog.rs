mod pg_tests {
    //! PostgreSQL integration coverage for the operator-owned Bifrost roster.

    use uuid::Uuid;
    use vala_sql::queries::forge_catalog_operator::list_active_tables_for_operator;
    use vala_sql::queries::olap_catalog::{get_by_fqn, list_table_page, upsert_table};
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::{Attribution, PrincipalId};
    use wyrd_sql::TenantConn;

    /// Canonical default layout JSON stored on every registration in this file.
    ///
    /// The catalog column is opaque JSON to `vala-sql`; these tests only need a
    /// value that matches the wire contract the server persists, so they build
    /// the hourly `wyrd_ingested_at` default rather than a bespoke shape.
    fn layout_fixture() -> serde_json::Value {
        serde_json::json!({
            "partition_granularity": "hour",
            "time_column": "wyrd_ingested_at",
            "sort_keys": [],
            "bloom_columns": []
        })
    }

    /// Proves Forge sees only active registrations in tenant/FQN order.
    ///
    /// # Panics
    ///
    /// Panics when the fixture, tenant seeding, registration upsert, deprecation
    /// update, or operator listing fails, or the listing is not exactly the two
    /// active rows in strictly ascending tenant/FQN order.
    #[tokio::test]
    async fn active_table_inventory_is_operator_visible_ordered_and_status_filtered() {
        let fixture = PgFixture::start().await.expect("fixture");
        let op = fixture.operator_pool();
        let first_tenant = DataTenantId::new_v7();
        let second_tenant = DataTenantId::new_v7();
        for tenant in [first_tenant, second_tenant] {
            fixture
                .seed_additional_tenant_with_uuid(
                    tenant,
                    &format!("test-{}", tenant.as_uuid().simple()),
                )
                .await
                .expect("seed tenant");
        }
        for (tenant, uid, fqn) in [
            (second_tenant, [2_u8; 16], "bifrost.bifrost.zeta"),
            (first_tenant, [1_u8; 16], "bifrost.bifrost.alpha"),
            (first_tenant, [3_u8; 16], "bifrost.bifrost.hidden"),
        ] {
            let mut conn = TenantConn::acquire(fixture.app_pool(), tenant)
                .await
                .expect("tenant connection");
            upsert_table(
                &mut conn,
                &uid,
                fqn,
                &[7_u8; 32],
                &layout_fixture(),
                Attribution::unresolved(),
            )
            .await
            .expect("insert registration");
            conn.commit().await.expect("commit registration");
        }
        let superuser = fixture.superuser_pool().expect("superuser");
        sqlx::query("UPDATE vala.bifrost_tables SET status = 'deprecated' WHERE data_tenant_id = $1 AND fqn = $2")
            .bind(first_tenant.as_uuid())
            .bind("bifrost.bifrost.hidden")
            .execute(&superuser)
            .await
            .expect("deprecate row");
        let rows = list_active_tables_for_operator(op)
            .await
            .expect("list active rows");
        assert_eq!(rows.len(), 2);
        assert!(
            rows.windows(2)
                .all(|pair| (pair[0].data_tenant_id, &pair[0].fqn)
                    < (pair[1].data_tenant_id, &pair[1].fqn))
        );
        assert!(rows.iter().all(|row| row.status == "active"));
    }

    /// A registration stores the verified subject/actor pair, and a repeat
    /// registration by another pair keeps the creating one.
    ///
    /// # Panics
    /// Panics when the fixture, upsert, or read fails, or the stored pair is
    /// not the creating one.
    #[tokio::test]
    async fn registration_keeps_its_creating_subject_and_actor() {
        let fixture = PgFixture::start().await.expect("fixture");
        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        let creator = Attribution::new(
            PrincipalId::new(Uuid::now_v7()),
            PrincipalId::new(Uuid::now_v7()),
        );
        let fqn = "bifrost.datasets.attributed";
        for attribution in [
            creator,
            Attribution::direct(PrincipalId::new(Uuid::now_v7())),
        ] {
            upsert_table(
                &mut conn,
                &[9_u8; 16],
                fqn,
                &[7_u8; 32],
                &layout_fixture(),
                attribution,
            )
            .await
            .expect("registration upserts");
        }
        let row = get_by_fqn(&mut conn, fqn)
            .await
            .expect("registration reads")
            .expect("registration exists");
        assert_eq!(
            (row.sub_principal_id, row.act_principal_id),
            (
                creator.sub_principal_id.as_uuid(),
                creator.act_principal_id.as_uuid()
            )
        );
    }

    /// A table page is one bounded index range: the tenant's own names in byte
    /// order, narrowed by prefix, continued after the last name, capped by limit.
    ///
    /// # Panics
    /// Panics when the fixture, seeding, registration, page read, or plan read
    /// fails, a page is not the expected names, or the plan skips the index.
    #[tokio::test]
    async fn table_page_is_one_bounded_tenant_range_in_byte_order() {
        let fixture = PgFixture::start().await.expect("fixture");
        let other = DataTenantId::new_v7();
        fixture
            .seed_additional_tenant_with_uuid(other, &format!("test-{}", other.as_uuid().simple()))
            .await
            .expect("seed tenant");
        let mut foreign = TenantConn::acquire(fixture.app_pool(), other)
            .await
            .expect("foreign connection");
        upsert_table(
            &mut foreign,
            &[1_u8; 16],
            "bifrost.traces.another",
            &[7_u8; 32],
            &layout_fixture(),
            Attribution::unresolved(),
        )
        .await
        .expect("foreign registration");
        foreign.commit().await.expect("commit foreign");

        let mut conn = fixture.tenant_conn().await.expect("tenant connection");
        // `Spans` sorts before `logs` in bytes, though not in a linguistic collation.
        for (uid, fqn) in [
            (2_u8, "bifrost.traces.spans"),
            (3, "bifrost.traces.Spans"),
            (4, "bifrost.traces.events"),
            (5, "bifrost.logs.records"),
            (6, "bifrost.tracesx.other"),
        ] {
            upsert_table(
                &mut conn,
                &[uid; 16],
                fqn,
                &[7_u8; 32],
                &layout_fixture(),
                Attribution::unresolved(),
            )
            .await
            .expect("registration");
        }
        let names = |rows: Vec<vala_sql::row_types::olap_catalog::BifrostTableListingRow>| {
            rows.into_iter().map(|row| row.fqn).collect::<Vec<_>>()
        };
        let first = names(
            list_table_page(&mut conn, "bifrost.traces.", "", 2)
                .await
                .expect("first page"),
        );
        assert_eq!(first, ["bifrost.traces.Spans", "bifrost.traces.events"]);
        let next = names(
            list_table_page(&mut conn, "bifrost.traces.", "bifrost.traces.events", 2)
                .await
                .expect("next page"),
        );
        assert_eq!(
            next,
            ["bifrost.traces.spans"],
            "the prefix excludes bifrost.tracesx and the other tenant"
        );
        let all = names(
            list_table_page(&mut conn, "", "", 500)
                .await
                .expect("unbounded prefix"),
        );
        assert_eq!(
            all,
            [
                "bifrost.logs.records",
                "bifrost.traces.Spans",
                "bifrost.traces.events",
                "bifrost.traces.spans",
                "bifrost.tracesx.other"
            ]
        );

        sqlx::query("SET LOCAL enable_seqscan = off")
            .execute(&mut **conn.transaction())
            .await
            .expect("disable sequential scans");
        let plan: Vec<String> = sqlx::query_scalar(
            r#"EXPLAIN SELECT fqn FROM vala.bifrost_tables
                WHERE data_tenant_id = wyrd.current_tenant()
                  AND fqn COLLATE "C" >= $1 AND fqn COLLATE "C" < $1 || chr(1114111)
                  AND fqn COLLATE "C" > $2
                ORDER BY fqn COLLATE "C" LIMIT $3"#,
        )
        .bind("bifrost.traces.")
        .bind("")
        .bind(101_i64)
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("plan");
        let plan = plan.join("\n");
        assert!(plan.contains("bifrost_tables_fqn_bytes_idx"), "{plan}");
        assert!(
            !plan.contains("Sort"),
            "the index already orders the page: {plan}"
        );
    }
}
