//! Integration tests for removing one deleted tenant's Bifrost rows.

mod pg_tests {
    use std::collections::BTreeSet;

    use sqlx::types::Uuid;
    use sqlx::{AssertSqlSafe, PgPool};
    use vala_sql::queries::tenant_removal::remove_tenant_tables;
    use wyrd_dev_fixtures::pg::PgFixture;
    use wyrd_spec::DataTenantId;

    /// `vala` tables whose rows outlive a tenant.
    const KEPT: [&str; 3] = [
        // Whole-deployment rows of the system owner.
        "cluster_nodes",
        // They still govern when the retained tables expire.
        "operator_expiration_defaults",
        "tenant_expiration_defaults",
    ];

    /// Lists the `vala` tables that can hold a tenant's row. The policies
    /// table has the column, but its canonical-scope rule requires it null.
    const TABLES_SQL: &str = "
SELECT c.relname::text FROM pg_class c
  JOIN pg_attribute a ON a.attrelid = c.oid AND a.attname = 'data_tenant_id'
 WHERE c.relnamespace = 'vala'::regnamespace AND c.relkind IN ('r', 'p')
   AND NOT c.relispartition AND c.relname <> 'oracle_admission_policies'
 ORDER BY 1";

    /// Runs `statements` in one operator transaction with every constraint
    /// and trigger in force.
    ///
    /// # Panics
    /// Panics when a statement is refused.
    async fn seed(pool: &PgPool, statements: String) {
        let mut tx = pool.begin().await.expect("transaction opens");
        sqlx::query("SET LOCAL app.operator = 'on'")
            .execute(&mut *tx)
            .await
            .expect("operator session");
        sqlx::raw_sql(AssertSqlSafe(statements))
            .execute(&mut *tx)
            .await
            .expect("rows are valid");
        tx.commit().await.expect("commits");
    }

    /// Writes one row of `tenant` to each table in [`KEPT`].
    ///
    /// # Panics
    /// Panics when a row is refused.
    async fn seed_kept(pool: &PgPool, tenant: DataTenantId) {
        let tenant = tenant.as_uuid();
        seed(
            pool,
            format!(
                "INSERT INTO vala.cluster_nodes
                     (data_tenant_id, node_id, role, advertise_addr, fencing_token,
                      started_at, heartbeat_at)
                 VALUES ('{tenant}', gen_random_uuid(), 'scribe', 'http://127.0.0.1:50051', 1,
                         now(), now());
                 INSERT INTO vala.operator_expiration_defaults
                     (data_tenant_id, horizon_amount, horizon_unit)
                 VALUES ('{tenant}', 90, 'days');
                 INSERT INTO vala.tenant_expiration_defaults
                     (data_tenant_id, horizon_amount, horizon_unit)
                 VALUES ('{tenant}', 30, 'days');"
            ),
        )
        .await;
    }

    /// Writes one open admission block of `tenant`.
    ///
    /// # Panics
    /// Panics when the row is refused.
    async fn seed_admission(pool: &PgPool, tenant: DataTenantId) {
        let tenant = tenant.as_uuid();
        seed(
            pool,
            format!(
                "INSERT INTO vala.oracle_admission_blocks
                     (block_id, allocation_id, scope_kind, data_tenant_id, query_class, units,
                      holder_node_id, holder_fencing_token, valid_from, expires_at)
                 VALUES (gen_random_uuid(), gen_random_uuid(), 'tenant', '{tenant}',
                         'interactive', 1, gen_random_uuid(), 1, now(),
                         now() + interval '1 hour');"
            ),
        )
        .await;
    }

    /// Registers `bifrost.{namespace}.{table}` for `tenant` with one row in
    /// each table that describes it: a published file and its batch, its
    /// expiration rules, and a snapshot expiration in progress. The file's
    /// trigger writes the publication revision.
    ///
    /// # Panics
    /// Panics when a row is refused.
    async fn seed_table(pool: &PgPool, tenant: DataTenantId, namespace: &str, table: &str) {
        let tenant = tenant.as_uuid();
        let namespace = format!("bifrost.{namespace}");
        let fqn = format!("{namespace}.{table}");
        let resource = format!("bifrost://{tenant}/{namespace}/{table}");
        let [uid, node, task, attempt, worker, operation] = std::array::from_fn(|_| Uuid::now_v7());
        seed(
            pool,
            format!(
                "INSERT INTO vala.bifrost_tables
                     (data_tenant_id, table_uid, fqn, fingerprint, physical_layout,
                      sub_principal_id, act_principal_id)
                 VALUES ('{tenant}', uuid_send('{uid}'), '{fqn}', sha256('{fqn}'), '{{}}',
                         gen_random_uuid(), gen_random_uuid());
                 INSERT INTO vala.bifrost_table_maintenance_authority
                     (data_tenant_id, catalog_name, namespace_name, table_name, table_uid)
                 VALUES ('{tenant}', 'wyrd-redux', '{namespace}', '{table}', uuid_send('{uid}'));
                 INSERT INTO vala.table_expiration_policies
                     (data_tenant_id, fqn, horizon_amount, horizon_unit)
                 VALUES ('{tenant}', '{fqn}', 7, 'days');
                 INSERT INTO vala.operator_expiration_rules
                     (data_tenant_id, fqn, horizon_amount, horizon_unit)
                 VALUES ('{tenant}', '{fqn}', 30, 'days');
                 INSERT INTO vala.scribe_batch_commits
                     (data_tenant_id, logical_table_fqn, batch_id, slice_set_digest, slice_count,
                      wal_node_id, wal_writer_epoch, wal_shard_id, wal_segment_sequence,
                      wal_lsn_min, wal_lsn_max, request_id, ingested_at, table_version)
                 VALUES ('{tenant}', '{fqn}', gen_random_uuid(), uuid_send(gen_random_uuid()), 1,
                         '{node}', 1, 0, 0, 1, 10, gen_random_uuid(), now(), 1);
                 INSERT INTO vala.file_list
                     (id, data_tenant_id, namespace, table_name, file_path, file_size, row_count,
                      min_event_time, max_event_time, partition_granularity, partition_start,
                      node_id, writer_epoch, wal_lsn_min, wal_lsn_max, promotion_record)
                 VALUES (gen_random_uuid(), '{tenant}', '{namespace}', '{table}',
                         '{tenant}/{namespace}/{table}/part-0.parquet', 1024, 10,
                         '2026-01-01T01:00:00Z', '2026-01-01T02:00:00Z', 'day',
                         '2026-01-01T00:00:00Z', '{node}', 1, 1, 10, '{{}}');
                 INSERT INTO vala.forge_tasks
                     (task_id, data_tenant_id, catalog_name, namespace_name, table_name, strategy,
                      base_snapshot_id, plan, plan_hash, estimated_files, estimated_bytes, state,
                      attempt_id, claimed_by, claim_expires_at, watermark_snapshot_id,
                      watermark_timestamp_ms, ready_at)
                 VALUES ('{task}', '{tenant}', 'wyrd-redux', '{namespace}', '{table}',
                         'snapshot_expiry', 77, '{{}}', sha256('{task}'), 1, 1024, 'running',
                         '{attempt}', '{worker}', now() + interval '10 minutes', 77, 1, now());
                 INSERT INTO vala.forge_operation_state
                     (data_tenant_id, resource, family, operation_id, phase, prepared_detail,
                      current_detail, prepared_at, updated_at)
                 VALUES ('{tenant}', '{resource}', 'snapshot_expire', '{operation}', 'prepared',
                         '{{}}', '{{}}', now(), now());
                 INSERT INTO vala.forge_snapshot_supersessions
                     (data_tenant_id, table_uid, snapshot_id, observed_at)
                 VALUES ('{tenant}', uuid_send('{uid}'), 76, now());
                 INSERT INTO vala.forge_snapshot_expiration_claims
                     (data_tenant_id, resource, family, operation_id, snapshot_id, task_id,
                      attempt_id, worker_id, table_uid, catalog_name, namespace_name, table_name,
                      table_uuid)
                 VALUES ('{tenant}', '{resource}', 'snapshot_expire', '{operation}', 76, '{task}',
                         '{attempt}', '{worker}', uuid_send('{uid}'), 'wyrd-redux',
                         '{namespace}', '{table}', gen_random_uuid());"
            ),
        )
        .await;
    }

    /// Every row of `tenant` in `tables`, as its table and its full content.
    ///
    /// # Panics
    /// Panics when a table cannot be read.
    async fn rows(
        pool: &PgPool,
        tables: &[String],
        tenant: DataTenantId,
    ) -> BTreeSet<(String, String)> {
        let mut found = BTreeSet::new();
        for table in tables {
            let contents: Vec<String> = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT to_jsonb(t)::text FROM vala.{table} t WHERE data_tenant_id = $1"
            )))
            .bind(tenant.as_uuid())
            .fetch_all(pool)
            .await
            .expect("table reads");
            found.extend(contents.into_iter().map(|row| (table.clone(), row)));
        }
        found
    }

    /// Two workspaces each hold valid rows for an ordinary table and for the
    /// three retained `system` tables. Removing one leaves it exactly its
    /// retained rows and leaves the other untouched; a second pass finds
    /// nothing. A tenant-keyed table added later fails here until it is
    /// seeded, so it cannot silently survive a deleted workspace.
    ///
    /// # Panics
    /// Panics when a row that should go stays, or one that should stay goes.
    #[tokio::test]
    async fn removal_empties_every_table_of_one_workspace_only() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let pool = fixture.superuser_pool().expect("superuser pool");
        let tables: Vec<String> = sqlx::query_scalar(TABLES_SQL)
            .fetch_all(&pool)
            .await
            .expect("tables list");
        let mut seeded = Vec::new();
        for slug in ["removal-gone", "removal-stays"] {
            let tenant = fixture
                .seed_additional_tenant(slug)
                .await
                .expect("tenant seeds");
            seed_kept(&pool, tenant).await;
            for table in ["usage_hourly", "storage_hourly", "audit_log"] {
                seed_table(&pool, tenant, "system", table).await;
            }
            let retained = rows(&pool, &tables, tenant).await;
            seed_admission(&pool, tenant).await;
            seed_table(&pool, tenant, "datasets", "orders").await;
            let all = rows(&pool, &tables, tenant).await;
            seeded.push((tenant, retained, all));
        }
        let (gone, retained, before) = &seeded[0];
        let (stays, _, untouched) = &seeded[1];
        let removable: Vec<&(String, String)> = before.difference(retained).collect();
        let covered: BTreeSet<&str> = removable
            .iter()
            .map(|(table, _)| table.as_str())
            .chain(KEPT)
            .collect();
        assert!(
            covered.iter().eq(tables.iter()),
            "every tenant table is seeded: {covered:?} of {tables:?}"
        );

        let mut passes = Vec::new();
        for _ in 0..2 {
            let mut conn = fixture
                .operator_pool()
                .begin_platform_audited()
                .await
                .expect("operator transaction opens");
            passes.push(
                remove_tenant_tables(&mut conn, *gone)
                    .await
                    .expect("rows are removed"),
            );
            conn.commit().await.expect("commits");
        }

        assert_eq!(&rows(&pool, &tables, *gone).await, retained);
        assert_eq!(&rows(&pool, &tables, *stays).await, untouched);
        assert_eq!(passes, [removable.len() as u64, 0]);
    }
}
