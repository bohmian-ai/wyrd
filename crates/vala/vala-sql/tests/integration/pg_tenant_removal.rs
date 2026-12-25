//! Integration tests for removing one deleted tenant's Bifrost rows.

mod pg_tests {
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

    /// Lists the `vala` tables keyed by tenant.
    const TABLES_SQL: &str = "
SELECT c.relname::text FROM pg_class c
  JOIN pg_attribute a ON a.attrelid = c.oid AND a.attname = 'data_tenant_id'
 WHERE c.relnamespace = 'vala'::regnamespace AND c.relkind IN ('r', 'p')
   AND NOT c.relispartition
 ORDER BY 1";

    /// Writes one row of `tenant` to `table`, filling each required column
    /// with any value of its type.
    ///
    /// # Panics
    /// Panics when a column has a type this cannot fill, or the row is refused.
    async fn fill(pool: &PgPool, table: &str, tenant: DataTenantId) {
        let columns: Vec<(String, String)> = sqlx::query_as(
            "SELECT quote_ident(attname), CASE
                    WHEN attname = 'data_tenant_id' THEN quote_literal($2::uuid) || '::uuid'
                    WHEN typname = 'uuid' THEN 'gen_random_uuid()'
                    WHEN typname IN ('timestamptz', 'date') THEN 'statement_timestamp()'
                    WHEN typname = 'interval' THEN quote_literal('1 day')
                    WHEN typname = 'bool' THEN 'false'
                    WHEN typname IN ('json', 'jsonb') THEN quote_literal('{}')
                    WHEN typname = 'bytea' THEN 'gen_random_uuid()::text::bytea'
                    WHEN typcategory = 'A' THEN quote_literal('{}')
                    WHEN typcategory = 'N' THEN '1'
                    ELSE 'gen_random_uuid()::text' END
               FROM pg_attribute JOIN pg_type t ON t.oid = atttypid
              WHERE attrelid = ('vala.' || $1)::regclass AND attnum > 0 AND NOT attisdropped
                AND attgenerated = '' AND attidentity = ''
                AND (attname = 'data_tenant_id' OR (attnotnull AND NOT atthasdef))",
        )
        .bind(table)
        .bind(tenant.as_uuid())
        .fetch_all(pool)
        .await
        .expect("columns read");
        let (names, values): (Vec<_>, Vec<_>) = columns.into_iter().unzip();
        let mut tx = pool.begin().await.expect("transaction opens");
        // Only presence matters here, so rows need no parents.
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await
            .expect("references are off");
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO vala.{table} ({}) VALUES ({})",
            names.join(", "),
            values.join(", ")
        )))
        .execute(&mut *tx)
        .await
        .unwrap_or_else(|error| panic!("{table} takes a row: {error}"));
        tx.commit().await.expect("commits");
    }

    /// The tables among `tables` that hold a row of `tenant`.
    ///
    /// # Panics
    /// Panics when a table cannot be read.
    async fn holding(pool: &PgPool, tables: &[String], tenant: DataTenantId) -> Vec<String> {
        let mut held = Vec::new();
        for table in tables {
            let any: bool = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT EXISTS (SELECT 1 FROM vala.{table} WHERE data_tenant_id = $1)"
            )))
            .bind(tenant.as_uuid())
            .fetch_one(pool)
            .await
            .expect("table reads");
            if any {
                held.push(table.clone());
            }
        }
        held
    }

    /// With a row of two workspaces in every table keyed by tenant, removing
    /// one leaves it only the kept tables and leaves the other everything. A
    /// second pass finds nothing. A table added later is filled here too, so
    /// it cannot silently survive a deleted workspace.
    ///
    /// # Panics
    /// Panics when a row that should go stays, or one that should stay goes.
    #[tokio::test]
    async fn removal_empties_every_table_of_one_workspace_only() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let pool = fixture.superuser_pool().expect("superuser pool");
        // Value rules belong to each table's own tests.
        sqlx::raw_sql(
            "DO $$ DECLARE rule record; BEGIN
               FOR rule IN SELECT conrelid::regclass AS owner, conname FROM pg_constraint
                            WHERE contype = 'c' AND connamespace = 'vala'::regnamespace
                              AND conislocal LOOP
                 EXECUTE format('ALTER TABLE %s DROP CONSTRAINT %I', rule.owner, rule.conname);
               END LOOP; END $$",
        )
        .execute(&pool)
        .await
        .expect("value rules drop");
        let tables: Vec<String> = sqlx::query_scalar(TABLES_SQL)
            .fetch_all(&pool)
            .await
            .expect("tables list");
        let mut tenants = Vec::new();
        for slug in ["removal-gone", "removal-stays"] {
            let tenant = fixture
                .seed_additional_tenant(slug)
                .await
                .expect("tenant seeds");
            for table in &tables {
                fill(&pool, table, tenant).await;
            }
            tenants.push(tenant);
        }

        let mut passes = Vec::new();
        for _ in 0..2 {
            let mut conn = fixture
                .operator_pool()
                .begin_platform_audited()
                .await
                .expect("operator transaction opens");
            passes.push(
                remove_tenant_tables(&mut conn, tenants[0])
                    .await
                    .expect("rows are removed"),
            );
            conn.commit().await.expect("commits");
        }

        assert_eq!(holding(&pool, &tables, tenants[0]).await, KEPT);
        assert_eq!(holding(&pool, &tables, tenants[1]).await, tables);
        assert!(passes[0] > 0 && passes[1] == 0, "{passes:?}");
    }
}
