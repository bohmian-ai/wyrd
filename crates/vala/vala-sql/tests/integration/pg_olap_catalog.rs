mod pg_tests {
    //! PostgreSQL integration coverage for the operator-owned Bifrost roster.

    use uuid::Uuid;
    use vala_sql::queries::forge_catalog_operator::list_active_tables_for_operator;
    use vala_sql::queries::olap_catalog::{
        PublishSnapshotOutcome, PublishSnapshotParams, RECENT_TABLES_SQL, get_by_fqn,
        list_recent_active_tables, list_table_page, publish_snapshot, upsert_table,
    };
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

    /// Tables each tenant registers in the recency test, enough that reading
    /// all of them costs more than walking the newest by index.
    const SEEDED_TABLES: i32 = 6_000;

    /// Name of the recency test's table `n`, registered `n`th.
    fn seeded(n: i32) -> String {
        format!("bifrost.datasets.t{n:05}")
    }

    /// Registers [`SEEDED_TABLES`] tables for `owner`, one a minute, the last
    /// deprecated, each with its authority row and a uid that sorts in
    /// registration order.
    ///
    /// # Panics
    /// Panics when the insert fails.
    async fn seed_tables(superuser: &sqlx::PgPool, owner: DataTenantId) {
        sqlx::query(
            "INSERT INTO vala.bifrost_tables
                 (data_tenant_id, table_uid, fqn, fingerprint, physical_layout, origin,
                  sub_principal_id, act_principal_id, status, registered_at, updated_at)
             SELECT $1, decode(lpad(to_hex(g), 32, '0'), 'hex'),
                    format('bifrost.datasets.t%s', lpad(g::text, 5, '0')),
                    decode(repeat('07', 32), 'hex'), $2, 'system', $1, $1,
                    CASE WHEN g = $3 THEN 'deprecated' ELSE 'active' END,
                    now() - ($3 + 60 - g) * interval '1 minute',
                    now() - ($3 + 60 - g) * interval '1 minute'
               FROM generate_series(1, $3) AS g",
        )
        .bind(owner.as_uuid())
        .bind(layout_fixture())
        .bind(SEEDED_TABLES)
        .execute(superuser)
        .await
        .expect("seed tables");
        sqlx::query(
            "INSERT INTO vala.bifrost_table_maintenance_authority
                 (data_tenant_id, catalog_name, namespace_name, table_name, table_uid)
             SELECT data_tenant_id, 'wyrd-redux', 'bifrost.datasets', split_part(fqn, '.', 3),
                    table_uid
               FROM vala.bifrost_tables WHERE data_tenant_id = $1",
        )
        .bind(owner.as_uuid())
        .execute(superuser)
        .await
        .expect("seed table authorities");
    }

    /// Publishes one bulk load of `name` as the server does, with no Scribe
    /// receipt.
    ///
    /// # Panics
    /// Panics when the Iceberg rows cannot be written or the publication does
    /// not succeed.
    async fn bulk_load(fixture: &PgFixture, tenant: DataTenantId, name: &str) {
        let catalog =
            sqlx::PgPool::connect(secrecy::ExposeSecret::expose_secret(fixture.catalog_dsn()))
                .await
                .expect("catalog pool");
        for ddl in [
            "CREATE TABLE IF NOT EXISTS iceberg_catalog.iceberg_tables (
                catalog_name VARCHAR(255) NOT NULL,
                table_namespace VARCHAR(255) NOT NULL,
                table_name VARCHAR(255) NOT NULL,
                metadata_location VARCHAR(1000),
                previous_metadata_location VARCHAR(1000),
                iceberg_type VARCHAR(5),
                PRIMARY KEY (catalog_name, table_namespace, table_name))",
            "CREATE TABLE IF NOT EXISTS iceberg_catalog.iceberg_table_versions (
                catalog_name VARCHAR(255) NOT NULL,
                table_namespace VARCHAR(255) NOT NULL,
                table_name VARCHAR(255) NOT NULL,
                table_uuid VARCHAR(36) NOT NULL,
                table_version BIGINT NOT NULL CHECK (table_version > 0),
                metadata_location VARCHAR(1000) NOT NULL,
                PRIMARY KEY (catalog_name, table_uuid, table_version))",
        ] {
            sqlx::query(ddl)
                .execute(&catalog)
                .await
                .expect("runtime catalog relation exists");
        }
        let superuser = fixture.superuser_pool().expect("superuser");
        let namespace = format!("bifrost.tenants.{tenant}.datasets");
        let uuid = Uuid::now_v7().to_string();
        let location = |version: u8| {
            format!(
                "file:///warehouse/{tenant}/datasets/{name}/metadata/0000{version}.metadata.json"
            )
        };
        sqlx::query(
            "INSERT INTO iceberg_catalog.iceberg_tables
                 (catalog_name, table_namespace, table_name, metadata_location, iceberg_type)
             VALUES ('wyrd-redux', $1, $2, $3, 'TABLE')",
        )
        .bind(&namespace)
        .bind(name)
        .bind(location(0))
        .execute(&superuser)
        .await
        .expect("seed the table pointer");
        sqlx::query(
            "INSERT INTO iceberg_catalog.iceberg_table_versions
                 (catalog_name, table_namespace, table_name, table_uuid, table_version,
                  metadata_location)
             VALUES ('wyrd-redux', $1, $2, $3, 1, $4)",
        )
        .bind(&namespace)
        .bind(name)
        .bind(&uuid)
        .bind(location(0))
        .execute(&superuser)
        .await
        .expect("seed the table version");

        let mut conn = TenantConn::acquire(fixture.app_pool(), tenant)
            .await
            .expect("tenant connection");
        let outcome = publish_snapshot(
            &mut conn,
            PublishSnapshotParams {
                namespace_name: "bifrost.datasets",
                table_name: name,
                table_uuid: &uuid,
                table_version: 1,
                expected_location: &location(0),
                published_location: &location(1),
                publication_deadline: None,
            },
        )
        .await
        .expect("publish the load");
        assert_eq!(outcome, PublishSnapshotOutcome::Published);
        conn.commit().await.expect("commit the load");
    }

    /// Recency ranks by publication, not registration, before the limit
    /// applies: tables registered thousands of rows earlier come first once a
    /// promoted Scribe publication or a bulk load commits on them. Inactive
    /// tables and other tenants never show.
    ///
    /// Proves one statement at both 1 and 50 rows via `StatementLog`, and an
    /// `EXPLAIN` plan that uses `bifrost_tables_active_updated_idx` with no
    /// sequential scan, no sort, and no lateral/nested-loop probes.
    ///
    /// # Panics
    /// Panics when the fixture, seeding, a read, statement count, or `EXPLAIN`
    /// fails, the order is wrong, or the plan scans/sorts.
    #[tokio::test]
    async fn recent_tables_rank_by_publication_within_a_bounded_window() {
        use crate::pg_scribe_batch_commits::pg_tests::StatementLog;
        use vala_sql::queries::file_list::HotFileCatalog;

        let fixture = PgFixture::start().await.expect("fixture");
        let tenant = fixture.data_tenant_id();
        let other = DataTenantId::new_v7();
        fixture
            .seed_additional_tenant_with_uuid(other, &format!("test-{}", other.as_uuid().simple()))
            .await
            .expect("seed tenant");
        let superuser = fixture.superuser_pool().expect("superuser");
        for owner in [tenant, other] {
            seed_tables(&superuser, owner).await;
        }
        sqlx::query("ANALYZE vala.bifrost_tables")
            .execute(&superuser)
            .await
            .expect("analyze");

        // Promote a Scribe file on an early table (well outside 1024 newest
        // registrations) and bulk-load another early table.
        let promoted_idx = 5_i32;
        let promoted_name = format!("t{promoted_idx:05}");
        let file_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO vala.file_list
                 (id, data_tenant_id, namespace, table_name, file_path,
                  file_size, row_count, min_event_time, max_event_time,
                  partition_granularity, partition_start, node_id, writer_epoch,
                  wal_lsn_min, wal_lsn_max, promotion_record,
                  compacted, committed_snapshot_id)
             VALUES ($1, $2, 'bifrost.datasets', $3, 'tenant/p.parquet',
                     64, 1, now(), now(),
                     'day', date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC',
                     $4, 1, 1, 2, '{\"fixture\": \"olap-catalog\"}'::jsonb,
                     false, NULL)",
        )
        .bind(file_id)
        .bind(tenant.as_uuid())
        .bind(&promoted_name)
        .bind(Uuid::now_v7())
        .execute(&superuser)
        .await
        .expect("seed file_list");
        let promoted_op = Uuid::now_v7();
        {
            let mut conn = TenantConn::acquire(fixture.app_pool(), tenant)
                .await
                .expect("tenant connection");
            let settled = HotFileCatalog::new("bifrost.datasets", &promoted_name)
                .settle_promoted(&mut conn, &[file_id], 42, promoted_op)
                .await
                .expect("settle promoted");
            assert_eq!(settled, 1);
            conn.commit().await.expect("commit promoted");
        }

        let bulk_loaded = 12_i32;
        bulk_load(&fixture, tenant, &format!("t{bulk_loaded:05}")).await;

        // Replaying the exact same settlement must still report 1 settled row
        // without advancing `updated_at` ahead of the newer bulk load.
        {
            let mut conn = TenantConn::acquire(fixture.app_pool(), tenant)
                .await
                .expect("tenant connection");
            let replayed = HotFileCatalog::new("bifrost.datasets", &promoted_name)
                .settle_promoted(&mut conn, &[file_id], 42, promoted_op)
                .await
                .expect("replay settle promoted");
            assert_eq!(replayed, 1, "replay must preserve affected row count");
            conn.commit().await.expect("commit replay");
        }

        let mut conn = TenantConn::acquire(fixture.app_pool(), tenant)
            .await
            .expect("tenant connection");
        assert_eq!(
            list_recent_active_tables(&mut conn, 3)
                .await
                .expect("recent tables"),
            [
                seeded(bulk_loaded),
                seeded(promoted_idx),
                seeded(SEEDED_TABLES - 1)
            ]
        );

        // Two-size StatementCapture: 1 row vs 50 rows must each execute exactly
        // 1 SQL statement total (no hidden auxiliary queries).
        for limit in [1_i64, 50_i64] {
            let (rows, log) =
                StatementLog::capture(list_recent_active_tables(&mut conn, limit)).await;
            let rows = rows.expect("bounded recent tables");
            assert_eq!(rows.len(), usize::try_from(limit).expect("positive"));
            assert_eq!(
                log.len(),
                1,
                "list_recent_active_tables(limit={limit}) must execute exactly 1 SQL statement total"
            );
            assert_eq!(log.count("SELECT fqn"), 1);
        }

        let all = list_recent_active_tables(&mut conn, 10_000)
            .await
            .expect("all active tables");
        assert_eq!(
            all.len(),
            usize::try_from(SEEDED_TABLES - 1).expect("positive"),
            "all active tables less the deprecated one"
        );
        assert!(!all.contains(&seeded(SEEDED_TABLES)));

        let plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF) {RECENT_TABLES_SQL}"
        )))
        .bind(256_i64)
        .fetch_all(&mut **conn.transaction())
        .await
        .expect("plan");
        let plan = plan.join("\n");
        assert!(plan.contains("bifrost_tables_active_updated_idx"), "{plan}");
        assert!(!plan.contains("Seq Scan"), "{plan}");
        assert!(!plan.contains("Sort"), "{plan}");
        assert!(!plan.contains("Nested Loop"), "{plan}");
    }
}
