mod pg_tests {
    //! Live Postgres Vala migration integration test.
    //!
    //! `pg_` placement keeps these cases out of the credential-free lanes;
    //! missing or malformed Wyrd database DSNs fail them.

    use secrecy::ExposeSecret;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_sql::dsn::ResolvedDsns;
    use wyrd_sql::{MIGRATION_LEASE_WAIT, OperatorPool};

    /// Fresh Vala migrations apply repeatedly without schema drift and leave
    /// the retired mutable `vala.drift_alerts` table absent.
    ///
    /// # Panics
    ///
    /// Panics when a migration fails, an owned schema is missing, or
    /// `vala.drift_alerts` still resolves after migrating.
    #[tokio::test]
    async fn vala_migrations_apply_and_are_idempotent() {
        let dsns = ResolvedDsns::from_env()
            .expect("pg_tests require configured Wyrd database DSNs (fail closed)");
        let pool = wyrd_sql::pool::build_pool(
            dsns.platform().expose_secret(),
            wyrd_sql::PoolConfig::migrator_defaults(),
        )
        .await
        .expect("platform pool");

        let mut lease = OperatorPool::from(pool.clone())
            .migration_lease(MIGRATION_LEASE_WAIT)
            .await
            .expect("migration lease acquires");
        wyrd_sql::migrate(&mut lease)
            .await
            .expect("wyrd migrate is idempotent");
        vala_sql::migrate(&mut lease)
            .await
            .expect("first vala migrate");
        vala_sql::migrate(&mut lease)
            .await
            .expect("second vala migrate is idempotent");
        lease.release().await.expect("migration lease releases");

        for schema in vala_sql::OWNED_SCHEMAS {
            let exists: (bool,) =
                sqlx::query_as("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)")
                    .bind(schema)
                    .fetch_one(&pool)
                    .await
                    .expect("schema query");
            assert!(exists.0, "{schema} schema exists after vala migrate");
        }
        let drift_alerts: (bool,) =
            sqlx::query_as("SELECT to_regclass('vala.drift_alerts') IS NULL")
                .fetch_one(&pool)
                .await
                .expect("to_regclass query succeeds");
        assert!(
            drift_alerts.0,
            "the retired vala.drift_alerts table is absent after vala migrate"
        );
        let namespaces: String = sqlx::query_scalar(
            "SELECT pg_get_constraintdef(oid) FROM pg_constraint \
             WHERE conname = 'forge_tasks_namespace_name_check'",
        )
        .fetch_one(&pool)
        .await
        .expect("Forge namespace constraint reads");
        assert!(
            !namespaces.contains("vala.") && namespaces.contains("bifrost.verification"),
            "Forge admits only current namespaces: {namespaces}"
        );
    }

    /// The forward migration retiring `vala.eval` upgrades a schema still
    /// holding Eval Forge tasks: it deletes only those tasks, keeps every
    /// other namespace's task, and then refuses a new `vala.eval` task.
    ///
    /// # Panics
    ///
    /// Panics when the old state cannot be restored, the migration fails, an
    /// Eval task survives, another task is lost, or `vala.eval` is admitted.
    #[tokio::test]
    async fn retired_verification_namespace_upgrades() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let pool = fixture.superuser_pool().expect("superuser pool");
        sqlx::raw_sql(
            "ALTER TABLE vala.forge_tasks DROP CONSTRAINT forge_tasks_namespace_name_check, \
             ADD CONSTRAINT forge_tasks_namespace_name_check CHECK (namespace_name IN \
             ('vala.system','vala.bifrost','vala.traces','vala.metrics','vala.logs','vala.eval',\
             'vala.drift','vala.verification','vala.dev','vala.datasets','vala.gateway'))",
        )
        .execute(&pool)
        .await
        .expect("the pre-retirement namespace constraint restores");
        let insert = |namespace: &'static str| {
            let task_id = uuid::Uuid::now_v7();
            let pool = pool.clone();
            async move {
                sqlx::query(
                    "INSERT INTO vala.forge_tasks (task_id,data_tenant_id,catalog_name,namespace_name,\
                     table_name,strategy,base_snapshot_id,plan,plan_hash,estimated_files,\
                     estimated_bytes,state,ready_at) VALUES ($1,$2,'wyrd-redux',$3,'t',\
                     'small_files',1,'{}'::jsonb,decode(repeat('00',32),'hex'),1,1,'ready',now())",
                )
                .bind(task_id)
                .bind(uuid::Uuid::now_v7())
                .bind(namespace)
                .execute(&pool)
                .await
                .map(|_| task_id)
            }
        };
        let retired = insert("vala.eval").await.expect("old Eval task inserts");
        let current = insert("vala.verification")
            .await
            .expect("current task inserts");

        sqlx::raw_sql(include_str!(
            "../../migrations/20261016000000_retire_eval_namespace.sql"
        ))
        .execute(&pool)
        .await
        .expect("the retirement migration applies");

        let remaining: Vec<uuid::Uuid> =
            sqlx::query_scalar("SELECT task_id FROM vala.forge_tasks WHERE task_id = ANY($1)")
                .bind(vec![retired, current])
                .fetch_all(&pool)
                .await
                .expect("tasks read");
        assert_eq!(remaining, vec![current]);
        assert!(
            insert("vala.eval").await.is_err(),
            "a new vala.eval task is refused"
        );
    }

    /// Exact migration 13 upgrades a real pre-Oracle schema and Scribe row.
    #[tokio::test]
    async fn old_scribe_membership_shape_is_preserved() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let pool = fixture.superuser_pool().expect("superuser pool");
        sqlx::raw_sql("DROP TABLE vala.cluster_nodes;")
            .execute(&pool)
            .await
            .expect("post-11 tables drop");
        sqlx::raw_sql(include_str!(
            "../../migrations/20260910000003_vala_cluster_nodes.sql"
        ))
        .execute(&pool)
        .await
        .expect("pre-11 cluster schema applies");
        let node_id = uuid::Uuid::now_v7();
        sqlx::query(
            "INSERT INTO vala.cluster_nodes \
             (node_id,role,advertise_addr,fencing_token,started_at,heartbeat_at,meta) \
             VALUES ($1,'scribe','http://scribe:5001',1,now(),now(),'{}'::jsonb)",
        )
        .bind(node_id)
        .execute(&pool)
        .await
        .expect("pre-11 Scribe row inserts");
        sqlx::raw_sql(include_str!(
            "../../migrations/20260910000013_oracle_coordination.sql"
        ))
        .execute(&pool)
        .await
        .expect("exact migration 13 applies");
        let row: (uuid::Uuid, i16, serde_json::Value, bool) = sqlx::query_as(
            "SELECT data_tenant_id,capability_version,capabilities,ready \
             FROM vala.cluster_nodes \
             WHERE node_id=$1 AND role='scribe'",
        )
        .bind(node_id)
        .fetch_one(&pool)
        .await
        .expect("preserved Scribe row reads");
        assert_eq!(
            row.0,
            uuid::Uuid::from(wyrd_spec::DataTenantId::SYSTEM_OWNER)
        );
        assert_eq!(row.1, 1);
        assert_eq!(
            row.2,
            serde_json::json!({"kind":"scribe_v1","tail_protocol_version":1})
        );
        assert!(!row.3);
        sqlx::query(
            "INSERT INTO vala.cluster_nodes \
             (data_tenant_id,node_id,role,advertise_addr,fencing_token,started_at,heartbeat_at,capabilities) \
             VALUES ($1,$2,'oracle','http://oracle:5002',1,now(),now(),$3)",
        )
        .bind(uuid::Uuid::from(wyrd_spec::DataTenantId::SYSTEM_OWNER))
        .bind(node_id)
        .bind(serde_json::json!({
            "kind":"oracle_v1",
            "storage_protocol_version":1
        }))
        .execute(&pool)
        .await
        .expect("same node Oracle role inserts under composite primary key");
        let roles: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM vala.cluster_nodes \
             WHERE data_tenant_id=$1 AND node_id=$2",
        )
        .bind(uuid::Uuid::from(wyrd_spec::DataTenantId::SYSTEM_OWNER))
        .bind(node_id)
        .fetch_one(&pool)
        .await
        .expect("role count reads");
        assert_eq!(roles, 2);
    }

    /// Proves snapshot publication upgrades a database already migrated past
    /// `20261029000000` (console A) and enforces the ordered maintenance-lock,
    /// post-wait deadline expiry, version/pointer CAS, and per-tenant pointer
    /// isolation contracts through `olap_catalog::publish_snapshot`.
    ///
    /// # Panics
    ///
    /// Panics if the upgrade migration, schema check, or any publication fence
    /// or cross-tenant isolation assertion fails.
    #[tokio::test]
    async fn snapshot_publication_upgrades_console_a_and_enforces_fences_per_tenant() {
        use std::time::Duration;

        use vala_sql::queries::olap_catalog::{
            PublishSnapshotOutcome, PublishSnapshotParams, bulk_admission_window, publish_snapshot,
            upsert_table,
        };
        use vala_sql::queries::oracle_reader_authority::BifrostTableMaintenanceAuthority;
        use vala_sql::row_types::oracle_reader_authority::TableAuthorityIdentity;
        use wyrd_spec::DataTenantId;
        use wyrd_spec::auth::Attribution;

        let fixture = PgFixture::start().await.expect("fixture starts");
        let pool = fixture.superuser_pool().expect("superuser pool");

        // 1. Simulate a database migrated at console A (`f9eac4dfec`): later
        //    migrations (`20261125..20261130`) are already applied, while
        //    `20261029000000_bifrost_snapshot_publication.sql` has never run.
        sqlx::raw_sql(
            "DROP FUNCTION vala.bifrost_lock_table_snapshot_publication(text, text); \
             DROP FUNCTION vala.bifrost_publish_table_snapshot(text, text, text, bigint, text, text, timestamptz); \
             DELETE FROM vala._sqlx_migrations WHERE version = 20261029000000;",
        )
        .execute(&pool)
        .await
        .expect("simulate pre-merge console A database state");

        let later_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM vala._sqlx_migrations WHERE version > 20261029000000",
        )
        .fetch_one(&pool)
        .await
        .expect("later console migrations present");
        assert!(
            later_count > 0,
            "upgrade test must have later console migrations already applied"
        );

        let operator = OperatorPool::from(pool.clone());
        let mut lease = operator
            .migration_lease(MIGRATION_LEASE_WAIT)
            .await
            .expect("migration lease acquires");
        vala_sql::migrate(&mut lease)
            .await
            .expect("upgrade migrator applies 20261029000000 cleanly");
        lease.release().await.expect("migration lease releases");
        vala_sql::verify_schema(&operator)
            .await
            .expect("schema verification passes after upgrade");

        // 2. Seed two distinct tenants owning the same logical table name.
        let tenant_a = fixture.data_tenant_id();
        let tenant_b = fixture
            .seed_additional_tenant("pub-tenant-b")
            .await
            .expect("seed tenant B");
        let table_uid_a = *uuid::Uuid::now_v7().as_bytes();
        let table_uid_b = *uuid::Uuid::now_v7().as_bytes();
        let uuid_a = uuid::Uuid::now_v7().to_string();
        let uuid_b = uuid::Uuid::now_v7().to_string();
        let ns_logical = "bifrost.datasets";
        let table_name = "shared_events";
        let loc_a_0 = format!(
            "file:///warehouse/{tenant_a}/datasets/shared_events/metadata/00000.metadata.json"
        );
        let loc_a_1 = format!(
            "file:///warehouse/{tenant_a}/datasets/shared_events/metadata/00001.metadata.json"
        );
        let loc_a_2 = format!(
            "file:///warehouse/{tenant_a}/datasets/shared_events/metadata/00002.metadata.json"
        );
        let loc_b_0 = format!(
            "file:///warehouse/{tenant_b}/datasets/shared_events/metadata/00000.metadata.json"
        );
        let loc_b_1 = format!(
            "file:///warehouse/{tenant_b}/datasets/shared_events/metadata/00001.metadata.json"
        );

        let vala = fixture.vala_postgres();
        let catalog =
            sqlx::PgPool::connect(secrecy::ExposeSecret::expose_secret(fixture.catalog_dsn()))
                .await
                .expect("catalog pool");
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS iceberg_catalog.iceberg_tables (
                catalog_name VARCHAR(255) NOT NULL,
                table_namespace VARCHAR(255) NOT NULL,
                table_name VARCHAR(255) NOT NULL,
                metadata_location VARCHAR(1000),
                previous_metadata_location VARCHAR(1000),
                iceberg_type VARCHAR(5),
                PRIMARY KEY (catalog_name, table_namespace, table_name))",
        )
        .execute(&catalog)
        .await
        .expect("runtime catalog relation exists");
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS iceberg_catalog.iceberg_table_versions (
                catalog_name VARCHAR(255) NOT NULL,
                table_namespace VARCHAR(255) NOT NULL,
                table_name VARCHAR(255) NOT NULL,
                table_uuid VARCHAR(36) NOT NULL,
                table_version BIGINT NOT NULL CHECK (table_version > 0),
                metadata_location VARCHAR(1000) NOT NULL,
                PRIMARY KEY (catalog_name, table_uuid, table_version))",
        )
        .execute(&catalog)
        .await
        .expect("runtime version relation exists");

        let layout = serde_json::json!({
            "partition_granularity": "hour",
            "time_column": "wyrd_ingested_at",
            "sort_keys": [],
            "bloom_columns": []
        });
        let fqn = format!("{ns_logical}.{table_name}");

        for (tenant, uid_bytes, table_uuid, loc) in [
            (tenant_a, table_uid_a, &uuid_a, &loc_a_0),
            (tenant_b, table_uid_b, &uuid_b, &loc_b_0),
        ] {
            let mut reg_conn = vala.tenant_conn(tenant).await.expect("tenant reg conn");
            upsert_table(
                &mut reg_conn,
                &uid_bytes,
                &fqn,
                &[7_u8; 32],
                &layout,
                Attribution::unresolved(),
            )
            .await
            .expect("register bifrost table");
            reg_conn.commit().await.expect("commit bifrost table");

            let phys_ns = format!("bifrost.tenants.{tenant}.datasets");
            sqlx::query(
                "INSERT INTO iceberg_catalog.iceberg_tables \
                 (catalog_name, table_namespace, table_name, metadata_location, previous_metadata_location, iceberg_type) \
                 VALUES ('wyrd-redux', $1, $2, $3, NULL, 'TABLE')",
            )
            .bind(&phys_ns)
            .bind(table_name)
            .bind(loc)
            .execute(&pool)
            .await
            .expect("seed iceberg_tables");
            sqlx::query(
                "INSERT INTO iceberg_catalog.iceberg_table_versions \
                 (catalog_name, table_namespace, table_name, table_uuid, table_version, metadata_location) \
                 VALUES ('wyrd-redux', $1, $2, $3, 1, $4)",
            )
            .bind(&phys_ns)
            .bind(table_name)
            .bind(table_uuid)
            .bind(loc)
            .execute(&pool)
            .await
            .expect("seed iceberg_table_versions");
        }

        let read_pointer = |tenant: DataTenantId| {
            let pool = pool.clone();
            let phys_ns = format!("bifrost.tenants.{tenant}.datasets");
            async move {
                sqlx::query_scalar::<_, String>(
                    "SELECT metadata_location FROM iceberg_catalog.iceberg_tables \
                     WHERE catalog_name = 'wyrd-redux' AND table_namespace = $1 AND table_name = $2",
                )
                .bind(phys_ns)
                .bind(table_name)
                .fetch_one(&pool)
                .await
                .expect("read persisted metadata_location")
            }
        };

        // 3. Independently verify initial persisted pointers for both tenants
        //    before any publication runs.
        assert_eq!(read_pointer(tenant_a).await, loc_a_0);
        assert_eq!(read_pointer(tenant_b).await, loc_b_0);

        // 3a. Valid publish advances tenant A once; tenant B stays untouched.
        let mut conn = vala.tenant_conn(tenant_a).await.expect("tenant A conn");
        let (_, valid_deadline) = bulk_admission_window(&mut conn, Duration::from_secs(60))
            .await
            .expect("valid deadline");
        let outcome = publish_snapshot(
            &mut conn,
            PublishSnapshotParams {
                namespace_name: ns_logical,
                table_name,
                table_uuid: &uuid_a,
                table_version: 1,
                expected_location: &loc_a_0,
                published_location: &loc_a_1,
                publication_deadline: Some(valid_deadline),
            },
        )
        .await
        .expect("valid publish executes");
        assert_eq!(outcome, PublishSnapshotOutcome::Published);
        conn.commit().await.expect("commit valid publish");
        assert_eq!(read_pointer(tenant_a).await, loc_a_1);
        assert_eq!(read_pointer(tenant_b).await, loc_b_0);

        // 3b. Stale expected pointer (at current version 1) returns Conflict;
        //     neither pointer changes.
        let mut conn = vala.tenant_conn(tenant_a).await.expect("tenant A conn");
        let stale_ptr = publish_snapshot(
            &mut conn,
            PublishSnapshotParams {
                namespace_name: ns_logical,
                table_name,
                table_uuid: &uuid_a,
                table_version: 1,
                expected_location: &loc_a_0,
                published_location: &loc_a_2,
                publication_deadline: Some(valid_deadline),
            },
        )
        .await
        .expect("stale pointer executes");
        assert_eq!(stale_ptr, PublishSnapshotOutcome::Conflict);
        conn.commit().await.expect("commit stale pointer");
        assert_eq!(read_pointer(tenant_a).await, loc_a_1);
        assert_eq!(read_pointer(tenant_b).await, loc_b_0);

        // 3c. Obsolete pinned definition: advance tenant A's current definition
        //     version to 2 while keeping `metadata_location` at `loc_a_1`, then
        //     attempt publication using the obsolete version 1 pin with the
        //     matching `loc_a_1` pointer. Must return Conflict and preserve
        //     both pointers.
        let phys_ns_a = format!("bifrost.tenants.{tenant_a}.datasets");
        sqlx::query(
            "INSERT INTO iceberg_catalog.iceberg_table_versions \
             (catalog_name, table_namespace, table_name, table_uuid, table_version, metadata_location) \
             VALUES ('wyrd-redux', $1, $2, $3, 2, $4)",
        )
        .bind(&phys_ns_a)
        .bind(table_name)
        .bind(&uuid_a)
        .bind(&loc_a_1)
        .execute(&pool)
        .await
        .expect("seed newer definition version 2 for tenant A");

        let mut conn = vala.tenant_conn(tenant_a).await.expect("tenant A conn");
        let obsolete_ver = publish_snapshot(
            &mut conn,
            PublishSnapshotParams {
                namespace_name: ns_logical,
                table_name,
                table_uuid: &uuid_a,
                table_version: 1,
                expected_location: &loc_a_1,
                published_location: &loc_a_2,
                publication_deadline: Some(valid_deadline),
            },
        )
        .await
        .expect("obsolete version executes");
        assert_eq!(obsolete_ver, PublishSnapshotOutcome::Conflict);
        conn.commit().await.expect("commit obsolete version");
        assert_eq!(read_pointer(tenant_a).await, loc_a_1);
        assert_eq!(read_pointer(tenant_b).await, loc_b_0);

        // 3d. Deadline crossed while blocked behind exclusive maintenance lock:
        //     prove via `pg_locks` that publication entered the lock wait
        //     BEFORE `short_deadline` expired on PostgreSQL's clock, prove the
        //     maintenance-before-table lock ordering by taking an independent
        //     `FOR UPDATE NOWAIT` lock on `iceberg_tables` during that wait,
        //     wait for PostgreSQL's clock to cross `short_deadline`, release
        //     maintenance, and observe `Expired` with unchanged pointers.
        let mut lock_conn = vala.tenant_conn(tenant_a).await.expect("lock conn");
        let (_, short_deadline) = bulk_admission_window(&mut lock_conn, Duration::from_millis(800))
            .await
            .expect("short deadline");
        let exclusive = BifrostTableMaintenanceAuthority::new(&mut lock_conn)
            .exclusive(TableAuthorityIdentity {
                tenant: tenant_a,
                table_uid: table_uid_a,
                catalog_name: "wyrd-redux".to_owned(),
                namespace_name: ns_logical.to_owned(),
                table_name: table_name.to_owned(),
            })
            .await
            .expect("acquire exclusive maintenance authority");

        let (pid_tx, pid_rx) = tokio::sync::oneshot::channel::<i32>();
        let vala_waiter = vala.clone();
        let uuid_a_wait = uuid_a.clone();
        let loc_a_1_wait = loc_a_1.clone();
        let loc_a_2_wait = loc_a_2.clone();
        let waiter = tokio::spawn(async move {
            let mut conn = vala_waiter
                .tenant_conn(tenant_a)
                .await
                .expect("waiter tenant A conn");
            let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                .fetch_one(&mut **conn.transaction())
                .await
                .expect("read waiter pg_backend_pid");
            let _ = pid_tx.send(pid);
            let outcome = publish_snapshot(
                &mut conn,
                PublishSnapshotParams {
                    namespace_name: ns_logical,
                    table_name,
                    table_uuid: &uuid_a_wait,
                    table_version: 2,
                    expected_location: &loc_a_1_wait,
                    published_location: &loc_a_2_wait,
                    publication_deadline: Some(short_deadline),
                },
            )
            .await
            .expect("post-wait publish executes");
            conn.commit().await.expect("commit waiter");
            outcome
        });

        let waiter_pid = pid_rx.await.expect("receive waiter pid");
        let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let blocked: i64 =
                sqlx::query_scalar("SELECT count(*) FROM pg_locks WHERE pid = $1 AND NOT granted")
                    .bind(waiter_pid)
                    .fetch_one(&pool)
                    .await
                    .expect("query pg_locks for blocked publisher");
            if blocked > 0 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < wait_deadline,
                "publisher never entered SQL lock wait behind exclusive maintenance authority"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Positive pre-expiry control: deadline is still valid while blocked.
        let still_valid: bool = sqlx::query_scalar("SELECT statement_timestamp() <= $1")
            .bind(short_deadline)
            .fetch_one(&pool)
            .await
            .expect("check PostgreSQL clock while blocked");
        assert!(
            still_valid,
            "publisher must enter maintenance lock wait while PostgreSQL clock is still <= short_deadline"
        );
        // Positive lock-ordering control: while the publisher is blocked on
        // maintenance authority, `iceberg_tables` must NOT be locked by it yet.
        let mut order_tx = pool.begin().await.expect("lock ordering tx");
        let unlocked_loc: String = sqlx::query_scalar(
            "SELECT metadata_location FROM iceberg_catalog.iceberg_tables \
             WHERE catalog_name = 'wyrd-redux' AND table_namespace = $1 AND table_name = $2 \
             FOR UPDATE NOWAIT",
        )
        .bind(&phys_ns_a)
        .bind(table_name)
        .fetch_one(&mut *order_tx)
        .await
        .expect("maintenance lock must be acquired before iceberg_tables row lock");
        assert_eq!(unlocked_loc, loc_a_1);
        order_tx.rollback().await.expect("release lock ordering tx");

        // Now wait until PostgreSQL's own clock crosses `short_deadline` while
        // maintenance is still held.
        let expiry_wait = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let crossed: bool = sqlx::query_scalar("SELECT statement_timestamp() > $1")
                .bind(short_deadline)
                .fetch_one(&pool)
                .await
                .expect("check PostgreSQL clock crossed short_deadline");
            if crossed {
                break;
            }
            assert!(
                tokio::time::Instant::now() < expiry_wait,
                "PostgreSQL clock did not cross short_deadline"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        drop(exclusive);
        lock_conn.rollback().await.expect("release exclusive lock");

        let expired = waiter.await.expect("waiter task joins");
        assert_eq!(
            expired,
            PublishSnapshotOutcome::Expired,
            "post-wait statement_timestamp() must reject deadline crossed under held lock"
        );
        assert_eq!(read_pointer(tenant_a).await, loc_a_1);
        assert_eq!(read_pointer(tenant_b).await, loc_b_0);

        // 3e. Second tenant advances only its own pointer.
        let mut conn_b = vala.tenant_conn(tenant_b).await.expect("tenant B conn");
        let (_, deadline_b) = bulk_admission_window(&mut conn_b, Duration::from_secs(60))
            .await
            .expect("tenant B deadline");
        let outcome_b = publish_snapshot(
            &mut conn_b,
            PublishSnapshotParams {
                namespace_name: ns_logical,
                table_name,
                table_uuid: &uuid_b,
                table_version: 1,
                expected_location: &loc_b_0,
                published_location: &loc_b_1,
                publication_deadline: Some(deadline_b),
            },
        )
        .await
        .expect("tenant B publish executes");
        assert_eq!(outcome_b, PublishSnapshotOutcome::Published);
        conn_b.commit().await.expect("commit tenant B");
        assert_eq!(read_pointer(tenant_a).await, loc_a_1);
        assert_eq!(read_pointer(tenant_b).await, loc_b_1);
    }
}
