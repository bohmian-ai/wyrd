pub(crate) mod pg_tests {
    //! Live Postgres migration integration test.
    //!
    //! `pg_` placement keeps these cases out of the credential-free lanes; a
    //! missing or malformed DSN fails the case rather than passing it. Run with:
    //!   scripts/postgres/with-test-postgres.sh -- \
    //!   cargo nextest run -p wyrd-sql --all-features --test integration

    use serde_json::Value;
    use sqlx::PgPool;
    use sqlx::types::Uuid;
    use std::time::Duration;
    use wyrd_dev_fixtures::pg::UnmigratedDatabase;
    use wyrd_runtime::AcceptedAuthority;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::{Attribution, PrincipalId};
    use wyrd_spec::storage::{StorageBackendKind, UploadId, WireProtocol};
    use wyrd_sql::pool::build_app_pool;
    use wyrd_sql::queries::auth::{
        TrustedIssuerWrite, WorkloadBindingWrite, delete_trusted_issuer, delete_workload_binding,
        delete_workload_bindings_for_issuer, insert_user, provision_system_principal,
        trusted_issuer_by_url, trusted_issuers_for_tenant, upsert_user_identity, user_by_id,
        user_id_by_identity, workload_binding_by_key, workload_binding_by_subject,
    };
    // `insert_trusted_issuer`/`insert_workload_binding` are referenced by full path
    // in `cloud_issuer_crud_write_path_conflict_and_cascade` because this test module
    // already defines local helpers of the same name with different signatures.
    use wyrd_sql::dsn::ResolvedDsns;
    use wyrd_sql::queries::auth::insert_trusted_issuer as insert_trusted_issuer_query;
    use wyrd_sql::queries::auth::insert_workload_binding as insert_workload_binding_query;
    use wyrd_sql::queries::storage;
    use wyrd_sql::{MIGRATION_LEASE_WAIT, OperatorPool, SqlError, TenantConn, WyrdPostgres};

    use crate::logins::{
        admin_database_url, app_database_url, database_url, owner_pool, platform_database_url,
    };

    const SYSTEM_TENANT_MIGRATION_VERSION: i64 = 20_260_601_000_015;

    /// The newest migration of the release before versioned bindings.
    const PRE_VERSIONED_BINDING_VERSION: i64 = 20_261_202_100_000;

    /// The newest migration before the execution queue selects progress.
    pub(crate) const PRE_VERIFICATION_PROGRESS_VERSION: i64 = 20_261_212_100_000;

    /// The migration after which the execution queue selects progress.
    pub(crate) const VERIFICATION_PROGRESS_VERSION: i64 = 20_261_220_100_000;

    /// Earlier-release state the versioned-binding upgrade accepts whole.
    const SUPPORTED_STATE: &str = include_str!("../fixtures/pre_versioned_bindings.sql");

    /// Each retired object the upgrade refuses: the words its refusal uses,
    /// the statement that adds it, and the one that removes it.
    const RETIRED_STATE: &[(&str, &str, &str)] = &[
        (
            "Card Trigger/nightly@1.0.0 is a retired kind",
            "INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash,
                   status, sub_principal_id, act_principal_id)
               VALUES ('00000000-0000-7000-8000-000000000099', :tenant, 'Trigger', 'nightly', '1.0.0',
                   '{}', 'h', 'active', '00000000-0000-7000-8000-000000000099',
                   '00000000-0000-7000-8000-000000000099')",
            "DELETE FROM wyrd.cards WHERE card_uid = '00000000-0000-7000-8000-000000000099'",
        ),
        (
            "Card Agent/legacy@1.0.0 uses a retired kind, activation or reaction",
            r#"INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash,
                   status, sub_principal_id, act_principal_id)
               VALUES ('00000000-0000-7000-8000-000000000099', :tenant, 'Agent', 'legacy', '1.0.0',
                   '{"verified_by":[{"verifier":{"kind":"Verifier","name":"drift","version":"1.0.0"},"runs_on":{"kind":"Trigger","name":"gone","version":"1.0.0"}}]}',
                   'h', 'active', '00000000-0000-7000-8000-000000000099',
                   '00000000-0000-7000-8000-000000000099')"#,
            "DELETE FROM wyrd.cards WHERE card_uid = '00000000-0000-7000-8000-000000000099'",
        ),
        (
            "Card Service/notifier@1.0.0 uses a retired kind, activation or reaction",
            r#"INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash,
                   status, sub_principal_id, act_principal_id)
               VALUES ('00000000-0000-7000-8000-000000000099', :tenant, 'Service', 'notifier', '1.0.0',
                   '{"verified_by":[{"on_failure":[{"kind":"notify","channel":{"kind":"slack"}}]}]}',
                   'h', 'pending', '00000000-0000-7000-8000-000000000099',
                   '00000000-0000-7000-8000-000000000099')"#,
            "DELETE FROM wyrd.cards WHERE card_uid = '00000000-0000-7000-8000-000000000099'",
        ),
        (
            "binding 00000000-0000-7000-8000-000000000099 has a retired activation or reaction",
            "INSERT INTO wyrd.verification_bindings (binding_id, data_tenant_id, owner_card_uid,
                   owner_card_kind, subject_occurrence_key, card_uid, verifier_card_uid, trigger_uid,
                   activation, schedule_cron)
               VALUES ('00000000-0000-7000-8000-000000000099', :tenant,
                   '00000000-0000-7000-8000-000000000002', 'Agent', '$owner',
                   '00000000-0000-7000-8000-000000000002', '00000000-0000-7000-8000-000000000098',
                   '00000000-0000-7000-8000-000000000097', 'schedule', '0 2 * * *')",
            "DELETE FROM wyrd.verification_bindings
              WHERE binding_id = '00000000-0000-7000-8000-000000000099'",
        ),
        (
            "role responders grants operators or triggers",
            r#"INSERT INTO wyrd.auth_roles (id, data_tenant_id, name, permissions, builtin)
               VALUES ('00000000-0000-7000-8000-000000000099', :tenant, 'responders',
                   '[{"resource":"operators","action":"invoke"}]', FALSE)"#,
            "DELETE FROM wyrd.auth_roles WHERE id = '00000000-0000-7000-8000-000000000099'",
        ),
        (
            "role binding 00000000-0000-7000-8000-000000000099 is scoped to a retired Card kind",
            r#"INSERT INTO wyrd.auth_role_bindings (data_tenant_id, id, role_id, group_id, scope, source)
               VALUES (:tenant, '00000000-0000-7000-8000-000000000099',
                   '00000000-0000-7000-8000-000000000041', '00000000-0000-7000-8000-000000000043',
                   '{"card":{"family":{"kind":"Operator","name":"pager"}}}', 'direct')"#,
            "DELETE FROM wyrd.auth_role_bindings WHERE id = '00000000-0000-7000-8000-000000000099'",
        ),
        (
            "API key 00000000-0000-7000-8000-000000000052 is limited to a retired grant",
            r#"UPDATE wyrd.auth_api_keys SET permission_ceiling = permission_ceiling || '["operators:read"]'
                WHERE id = '00000000-0000-7000-8000-000000000052'"#,
            "UPDATE wyrd.auth_api_keys SET permission_ceiling = permission_ceiling - 'operators:read'
              WHERE id = '00000000-0000-7000-8000-000000000052'",
        ),
        (
            "unfinished dispatch 00000000-0000-7000-8000-000000000099 targets an Operator Card",
            "INSERT INTO wyrd.operator_dispatches (dispatch_id, data_tenant_id, execution_id,
                   operator_uid, status, attempts, next_attempt_at, failure_context, created_at, updated_at)
               VALUES ('00000000-0000-7000-8000-000000000099', :tenant,
                   '00000000-0000-7000-8000-000000000022', '00000000-0000-7000-8000-000000000098',
                   'retrying', 1, now(), '{}', now(), now())",
            "DELETE FROM wyrd.operator_dispatches
              WHERE dispatch_id = '00000000-0000-7000-8000-000000000099'",
        ),
        (
            "unfinished execution 00000000-0000-7000-8000-000000000021 reacts through an Operator Card",
            r#"UPDATE wyrd.verifier_executions
                  SET operators = '[{"uid":"00000000-0000-7000-8000-000000000004"}]'
                WHERE execution_id = '00000000-0000-7000-8000-000000000021'"#,
            r#"UPDATE wyrd.verifier_executions SET operators = '[{"digest":"sha256:hook"}]'
                WHERE execution_id = '00000000-0000-7000-8000-000000000021'"#,
        ),
        (
            "unfinished execution 00000000-0000-7000-8000-000000000021 holds a retired grant",
            r#"UPDATE wyrd.verifier_executions
                  SET authority = jsonb_insert(authority, '{principal,effective_permissions,grants,0}', '{"resource":"operators","action":"invoke","scope":"all"}')
                WHERE execution_id = '00000000-0000-7000-8000-000000000021'"#,
            "UPDATE wyrd.verifier_executions
                SET authority = authority #- '{principal,effective_permissions,grants,0}'
              WHERE execution_id = '00000000-0000-7000-8000-000000000021'",
        ),
        (
            "unfinished execution 00000000-0000-7000-8000-000000000021 holds a retired grant",
            r#"UPDATE wyrd.verifier_executions
                  SET authority = jsonb_insert(authority, '{principal,effective_permissions,grants,0}', '{"resource":"cards","action":"read","scope":{"card":{"version":{"kind":"Operator","name":"pager","uid":"00000000-0000-7000-8000-000000000004"}}}}')
                WHERE execution_id = '00000000-0000-7000-8000-000000000021'"#,
            "UPDATE wyrd.verifier_executions
                SET authority = authority #- '{principal,effective_permissions,grants,0}'
              WHERE execution_id = '00000000-0000-7000-8000-000000000021'",
        ),
        (
            "unfinished execution 00000000-0000-7000-8000-000000000021 holds a retired grant",
            r#"UPDATE wyrd.verifier_executions
                  SET authority = jsonb_insert(authority, '{principal,effective_permissions,ceilings}', '[[{"resource":"cards","action":"read","scope":{"card":{"family":{"kind":"Trigger","name":"nightly"}}}}]]')
                WHERE execution_id = '00000000-0000-7000-8000-000000000021'"#,
            "UPDATE wyrd.verifier_executions
                SET authority = authority #- '{principal,effective_permissions,ceilings}'
              WHERE execution_id = '00000000-0000-7000-8000-000000000021'",
        ),
        (
            "unfinished execution 00000000-0000-7000-8000-000000000022 holds a retired grant",
            r#"UPDATE wyrd.verifier_executions
                  SET authority = jsonb_insert(authority, '{principal,effective_permissions,grants,0}', '{"resource":"operators","action":"invoke","scope":"all"}')
                WHERE execution_id = '00000000-0000-7000-8000-000000000022';
               INSERT INTO wyrd.operator_dispatches (dispatch_id, data_tenant_id, execution_id,
                   operator_digest, status, attempts, next_attempt_at, failure_context, created_at, updated_at)
               VALUES ('00000000-0000-7000-8000-000000000099', :tenant,
                   '00000000-0000-7000-8000-000000000022', 'sha256:hook', 'retrying', 1, now(), '{}',
                   now(), now())"#,
            "DELETE FROM wyrd.operator_dispatches
              WHERE dispatch_id = '00000000-0000-7000-8000-000000000099';
             UPDATE wyrd.verifier_executions
                SET authority = authority #- '{principal,effective_permissions,grants,0}'
              WHERE execution_id = '00000000-0000-7000-8000-000000000022'",
        ),
        (
            "Card Agent/prompted@1.0.0 uses a retired kind, activation or reaction",
            r#"INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash,
                   status, sub_principal_id, act_principal_id)
               VALUES ('00000000-0000-7000-8000-000000000099', :tenant, 'Agent', 'prompted', '1.0.0',
                   '{"prompt":{"kind":"Audit","name":"event","version":"1.0.0"}}',
                   'h', 'active', '00000000-0000-7000-8000-000000000099',
                   '00000000-0000-7000-8000-000000000099')"#,
            "DELETE FROM wyrd.cards WHERE card_uid = '00000000-0000-7000-8000-000000000099'",
        ),
        (
            "Card Service/composed@1.0.0 uses a retired kind, activation or reaction",
            r#"INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash,
                   status, sub_principal_id, act_principal_id)
               VALUES ('00000000-0000-7000-8000-000000000099', :tenant, 'Service', 'composed', '1.0.0',
                   '{"components":[{"alias":"a","ref":{"kind":"Policy","name":"event","version":"1.0.0"}}]}',
                   'h', 'active', '00000000-0000-7000-8000-000000000099',
                   '00000000-0000-7000-8000-000000000099')"#,
            "DELETE FROM wyrd.cards WHERE card_uid = '00000000-0000-7000-8000-000000000099'",
        ),
        (
            "Card Data/split@1.0.0 uses a retired kind, activation or reaction",
            r#"INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash,
                   status, sub_principal_id, act_principal_id)
               VALUES ('00000000-0000-7000-8000-000000000099', :tenant, 'Data', 'split', '1.0.0',
                   '{"splits":{"train":{"strategy":{"kind":"Materialized","value":{"kind":"Source","name":"event","version":"1.0.0"}}}}}',
                   'h', 'active', '00000000-0000-7000-8000-000000000099',
                   '00000000-0000-7000-8000-000000000099')"#,
            "DELETE FROM wyrd.cards WHERE card_uid = '00000000-0000-7000-8000-000000000099'",
        ),
        (
            "Card Verifier/mounted@1.0.0 uses a retired kind, activation or reaction",
            r#"INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash,
                   status, sub_principal_id, act_principal_id)
               VALUES ('00000000-0000-7000-8000-000000000099', :tenant, 'Verifier', 'mounted', '1.0.0',
                   '{"steps":[{"id":"s","action":{"kind":"agent","agent":{},"workspace":{"/inputs/a":{"artifact":{"card":{"kind":"Source","name":"event","version":"1.0.0"}}}}}}]}',
                   'h', 'active', '00000000-0000-7000-8000-000000000099',
                   '00000000-0000-7000-8000-000000000099')"#,
            "DELETE FROM wyrd.cards WHERE card_uid = '00000000-0000-7000-8000-000000000099'",
        ),
        (
            "Card Verifier/coded@1.0.0 uses a retired kind, activation or reaction",
            r#"INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash,
                   status, sub_principal_id, act_principal_id)
               VALUES ('00000000-0000-7000-8000-000000000099', :tenant, 'Verifier', 'coded', '1.0.0',
                   '{"requirements":[{"id":"r","check":{"kind":"code","source":{"artifact":{"card":{"kind":"Audit","name":"event","version":"1.0.0"}}}}}]}',
                   'h', 'active', '00000000-0000-7000-8000-000000000099',
                   '00000000-0000-7000-8000-000000000099')"#,
            "DELETE FROM wyrd.cards WHERE card_uid = '00000000-0000-7000-8000-000000000099'",
        ),
    ];

    /// Migrates Wyrd under a freshly acquired migration lease, as the one-off
    /// `wyrd-server migrate` does, releasing the lease whatever the outcome.
    ///
    /// # Errors
    /// Returns the lease or migration failure unchanged.
    pub(crate) async fn migrate_under_lease(pool: &PgPool) -> Result<(), SqlError> {
        let mut lease = OperatorPool::from(pool.clone())
            .migration_lease(MIGRATION_LEASE_WAIT)
            .await?;
        let result = wyrd_sql::migrate(&mut lease).await;
        let released = lease.release().await;
        result.and(released)
    }

    /// Competing migrators are serialized by one bounded database-wide lease.
    ///
    /// While one migrator holds the lease, a second waits no longer than its
    /// bound and fails with a conflict instead of entering any stage; once the
    /// holder fails (its session ends) or releases normally, a retry acquires
    /// the lease and migrates.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, a competitor acquires the held
    /// lease or waits beyond its bound, or a retry cannot acquire the freed
    /// lease and migrate.
    #[tokio::test]
    async fn migration_lease_serializes_and_bounds_competing_migrators() {
        let fixture = wyrd_dev_fixtures::pg::PgFixture::start()
            .await
            .expect("fixture starts");
        let store = OperatorPool::from(fixture.superuser_pool().expect("owner pool"));
        let bound = Duration::from_millis(300);

        let holder = store
            .migration_lease(bound)
            .await
            .expect("first migrator takes the lease");
        let started = std::time::Instant::now();
        let competing = store.migration_lease(bound).await;
        assert!(
            matches!(competing, Err(SqlError::Conflict { .. })),
            "a competing migrator must be refused while the lease is held"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the competing migrator waited {:?}, beyond its bound",
            started.elapsed()
        );

        drop(holder);
        let mut retry = store
            .migration_lease(MIGRATION_LEASE_WAIT)
            .await
            .expect("a retry takes the lease after the holder's session ends");
        wyrd_sql::migrate(&mut retry)
            .await
            .expect("the retry migrates under the lease");
        retry.release().await.expect("the retry releases the lease");
        store
            .migration_lease(bound)
            .await
            .expect("the lease is free after a normal release")
            .release()
            .await
            .expect("the lease releases");
    }

    /// A tenant policy keyed on the wrong column fails both readiness checks.
    ///
    /// Rewriting `wyrd.auth_users`' named `tenant_isolation` policy to compare
    /// the row's own `id` keeps its name, role, command, permissiveness, and
    /// RLS flags valid, so only the exact expression check can catch it. The
    /// owner post-migration check `wyrd-server migrate` runs and the serving
    /// validation boot runs must both refuse it, and both pass once the
    /// approved `data_tenant_id` expression is restored.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, the policy cannot be rewritten,
    /// either check accepts the wrong column, or either refuses the restored
    /// policy.
    #[tokio::test]
    async fn tenant_policy_on_another_column_fails_readiness() {
        let fixture = wyrd_dev_fixtures::pg::PgFixture::start()
            .await
            .expect("fixture starts");
        let owner_pool = fixture.superuser_pool().expect("owner pool");
        let owner = wyrd_sql::OperatorPool::from(owner_pool.clone());
        let serving = fixture.wyrd_postgres();
        let set_policy_column = |column: &'static str| {
            let owner_pool = owner_pool.clone();
            async move {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "ALTER POLICY tenant_isolation ON wyrd.auth_users \
                     USING ({column} = wyrd.current_tenant()) \
                     WITH CHECK ({column} = wyrd.current_tenant())"
                )))
                .execute(&owner_pool)
                .await
                .expect("owner rewrites the policy");
            }
        };

        set_policy_column("id").await;
        for (check, result) in [
            (
                "owner post-migration",
                wyrd_sql::verify_schema(&owner).await,
            ),
            ("serving", serving.validate_schema().await),
        ] {
            assert!(
                matches!(&result, Err(SqlError::SchemaNotReady { detail }) if detail.contains("wyrd.auth_users")),
                "{check} validation must refuse a policy keyed on id, got {result:?}"
            );
        }

        set_policy_column("data_tenant_id").await;
        wyrd_sql::verify_schema(&owner)
            .await
            .expect("owner post-migration validation passes once restored");
        serving
            .validate_schema()
            .await
            .expect("serving validation passes once restored");
    }

    /// One ordinary `WYRD_DATABASE_URL` login that owns a fresh database
    /// migrates and serves both pools, and a separate tenant login stays
    /// confined to its tenant even when it claims an operator session.
    ///
    /// On a fresh database the owning login is refused before migration,
    /// migrates, then passes readiness and runs tenant, platform, and
    /// slug-resolution work, with row-level security hiding one tenant's rows
    /// from another while the operator pool sees every tenant. A superuser
    /// serving alone is refused. With the separate tenant login, readiness
    /// passes, and a tenant transaction that sets `app.operator` still sees
    /// only its own tenant's rows.
    ///
    /// # Panics
    /// Panics when the tenant, platform, or superuser login is missing or
    /// malformed, a database step fails, readiness accepts an unmigrated
    /// database or a superuser serving alone, or a tenant sees another tenant's
    /// rows.
    #[tokio::test]
    async fn single_url_boot_and_separate_url_regression() {
        let tenant_url = app_database_url();
        let platform_url = platform_database_url();
        let admin_url = admin_database_url();
        let database = UnmigratedDatabase::create()
            .await
            .expect("fresh database creates");
        let name: String = sqlx::query_scalar("SELECT current_database()::text")
            .fetch_one(database.migrator_pool())
            .await
            .expect("database name reads");
        let on_database = |url: &str| {
            let mut url = url::Url::parse(url).expect("test URL parses");
            url.set_path(&name);
            url.to_string()
        };
        let resolve = |app: &str, platform: Option<&str>| {
            ResolvedDsns::resolve(Some(on_database(app)), platform.map(on_database))
                .expect("test DSNs resolve")
        };
        let readiness = |dsns: ResolvedDsns| async move {
            WyrdPostgres::connect_from_dsns(&dsns)
                .await
                .expect("serving pools build")
                .validate_schema()
                .await
        };

        let shared = resolve(&platform_url, None);
        assert!(shared.shares_login());
        assert!(
            matches!(
                readiness(shared.clone()).await,
                Err(SqlError::SchemaNotReady { .. })
            ),
            "an unmigrated database must not serve"
        );

        migrate_under_lease(database.migrator_pool())
            .await
            .expect("the owning login migrates");
        let serving = WyrdPostgres::connect_from_dsns(&shared)
            .await
            .expect("shared-login pools build");
        serving
            .validate_schema()
            .await
            .expect("the owning login serves alone");
        let operator = serving.operator_pool().expect("platform pool exists");
        let data_tenant_id = DataTenantId::new_v7();
        insert_tenant(operator.pool(), data_tenant_id, "single-url").await;
        let slug = "single-url".parse().expect("slug parses");
        assert_eq!(
            serving
                .resolve_tenant_slug(&slug)
                .await
                .expect("platform slug resolution runs"),
            Some(data_tenant_id)
        );
        let mut conn = serving
            .tenant_conn(data_tenant_id)
            .await
            .expect("tenant transaction opens on the shared login");
        provision_system_principal(&mut conn, Attribution::unresolved())
            .await
            .expect("tenant work runs on the shared login");
        conn.commit().await.expect("tenant work commits");
        let other_tenant = DataTenantId::new_v7();
        insert_tenant(operator.pool(), other_tenant, "single-url-other").await;
        let count_accounts = "SELECT count(*) FROM wyrd.auth_service_accounts";
        let mut other = serving
            .tenant_conn(other_tenant)
            .await
            .expect("second tenant transaction opens");
        assert_eq!(
            sqlx::query_scalar::<_, i64>(count_accounts)
                .fetch_one(&mut **other.transaction())
                .await
                .expect("second tenant reads its accounts"),
            0,
            "row-level security must hide the first tenant's rows on the shared login"
        );
        drop(other);
        assert!(
            sqlx::query_scalar::<_, i64>(count_accounts)
                .fetch_one(operator.pool())
                .await
                .expect("the operator pool reads every tenant")
                > 0,
            "the operator pool must see every tenant's rows"
        );

        assert!(
            matches!(
                readiness(resolve(&admin_url, None)).await,
                Err(SqlError::SchemaNotReady { ref detail }) if detail.contains("superuser")
            ),
            "a superuser serving alone must be refused"
        );

        let separate = WyrdPostgres::connect_from_dsns(&resolve(&tenant_url, Some(&platform_url)))
            .await
            .expect("two-login pools build");
        separate
            .validate_schema()
            .await
            .expect("the separate tenant and platform logins serve");
        let mut claimed = separate
            .tenant_conn(other_tenant)
            .await
            .expect("tenant transaction opens on the tenant login");
        sqlx::query("SELECT set_config('app.operator', 'on', true)")
            .execute(&mut **claimed.transaction())
            .await
            .expect("the tenant login sets the operator flag");
        assert_eq!(
            sqlx::query_scalar::<_, i64>(count_accounts)
                .fetch_one(&mut **claimed.transaction())
                .await
                .expect("the flagged tenant reads its accounts"),
            0,
            "the operator flag must give a separate tenant login no other tenant's rows"
        );
    }

    /// The system-owner seed is exact, repeatable, and rejects ambiguous ownership.
    ///
    /// # Panics
    /// Panics when the fixture cannot start, the seeded row differs, a
    /// compatible replay fails, or the migration accepts or overwrites a
    /// conflicting owner.
    #[tokio::test]
    async fn system_owner_seed_migration_is_strict_and_idempotent() {
        let fixture = wyrd_dev_fixtures::pg::PgFixture::start()
            .await
            .expect("fixture starts with fresh migration");
        let pool = fixture.superuser_pool().expect("migrator pool");
        let system_id = DataTenantId::SYSTEM_OWNER.as_uuid();

        let exact: (
            String,
            String,
            String,
            Option<chrono::DateTime<chrono::Utc>>,
        ) = sqlx::query_as(
            "SELECT slug, display_name, status, deleted_at
                   FROM platform.tenants
                  WHERE data_tenant_id = $1",
        )
        .bind(system_id)
        .fetch_one(&pool)
        .await
        .expect("fresh migration seeds system tenant");
        assert_eq!(
            exact,
            (
                "wyrd-system".to_owned(),
                "Wyrd System".to_owned(),
                "active".to_owned(),
                None,
            )
        );

        migrate_under_lease(&pool)
            .await
            .expect("repeat migration is idempotent");
        sqlx::query("DELETE FROM wyrd._sqlx_migrations WHERE version = $1")
            .bind(SYSTEM_TENANT_MIGRATION_VERSION)
            .execute(&pool)
            .await
            .expect("remove migration ledger for compatible-state proof");
        migrate_under_lease(&pool)
            .await
            .expect("exact compatible preexistence is accepted");

        sqlx::query(
            "UPDATE platform.tenants
                SET display_name = 'Impostor System'
              WHERE data_tenant_id = $1",
        )
        .bind(system_id)
        .execute(&pool)
        .await
        .expect("stage incompatible sentinel");
        sqlx::query("DELETE FROM wyrd._sqlx_migrations WHERE version = $1")
            .bind(SYSTEM_TENANT_MIGRATION_VERSION)
            .execute(&pool)
            .await
            .expect("remove migration ledger for conflict proof");
        assert!(
            migrate_under_lease(&pool).await.is_err(),
            "incompatible system tenant attributes must fail"
        );
        let display_name: (String,) =
            sqlx::query_as("SELECT display_name FROM platform.tenants WHERE data_tenant_id = $1")
                .bind(system_id)
                .fetch_one(&pool)
                .await
                .expect("conflicting sentinel remains");
        assert_eq!(display_name.0, "Impostor System");

        sqlx::query(
            "UPDATE platform.tenants
                SET display_name = 'Wyrd System'
              WHERE data_tenant_id = $1",
        )
        .bind(system_id)
        .execute(&pool)
        .await
        .expect("restore exact sentinel");
        migrate_under_lease(&pool)
            .await
            .expect("restored exact sentinel migrates");

        sqlx::query("DELETE FROM platform.tenants WHERE data_tenant_id = $1")
            .bind(system_id)
            .execute(&pool)
            .await
            .expect("remove sentinel for slug conflict");
        let conflicting_tenant = DataTenantId::new_v7();
        sqlx::query(
            "INSERT INTO platform.tenants
                (data_tenant_id, slug, display_name, status)
             VALUES ($1, 'wyrd-system', 'Conflicting Tenant', 'active')",
        )
        .bind(conflicting_tenant.as_uuid())
        .execute(&pool)
        .await
        .expect("stage canonical slug conflict");
        sqlx::query("DELETE FROM wyrd._sqlx_migrations WHERE version = $1")
            .bind(SYSTEM_TENANT_MIGRATION_VERSION)
            .execute(&pool)
            .await
            .expect("remove migration ledger for slug conflict proof");
        assert!(
            migrate_under_lease(&pool).await.is_err(),
            "canonical slug ownership by another tenant must fail"
        );
        let owner: (Uuid,) = sqlx::query_as(
            "SELECT data_tenant_id FROM platform.tenants WHERE slug = 'wyrd-system'",
        )
        .fetch_one(&pool)
        .await
        .expect("conflicting slug owner remains");
        assert_eq!(owner.0, conflicting_tenant.as_uuid());
    }

    /// Version immediately before the SYSTEM principal migration, whose
    /// backfill provisions every tenant that already exists.
    const PRE_SYSTEM_PRINCIPAL_VERSION: i64 = 20_260_601_000_027;

    /// Read the creation pair of the current tenant's SYSTEM principal as
    /// `(id, sub, act)`.
    ///
    /// # Panics
    /// Panics when the tenant has no SYSTEM principal or the read fails.
    async fn system_creation(conn: &mut TenantConn<'_>) -> (Uuid, Uuid, Uuid) {
        sqlx::query_as(
            "SELECT id, sub_principal_id, act_principal_id FROM wyrd.auth_service_accounts \
              WHERE principal_kind = 'system'",
        )
        .fetch_one(&mut **conn.transaction())
        .await
        .expect("the tenant has one SYSTEM principal")
    }

    /// SYSTEM is created by its verified creator or, with none, by the
    /// no-verified-caller sentinel, and never by itself (spec r5 AC-019).
    ///
    /// The defining migration's backfill and fixture seeding have no caller,
    /// so their SYSTEM rows carry the sentinel pair. Provisioning that names a
    /// creator records it, a later call with another creator keeps the first
    /// pair and id, and the platform creator is accepted although it is no
    /// tenant principal.
    ///
    /// # Panics
    /// Panics when the database cannot be created, a migration or provisioning
    /// step fails, or a SYSTEM row carries another creator pair.
    #[tokio::test]
    async fn system_creation_uses_explicit_creator_or_sentinel() {
        let sentinel = Attribution::unresolved();
        let sentinel = (
            sentinel.sub_principal_id.as_uuid(),
            sentinel.act_principal_id.as_uuid(),
        );

        let database = UnmigratedDatabase::create()
            .await
            .expect("empty database creates");
        let pool = database.migrator_pool();
        {
            let mut conn = pool.acquire().await.expect("migrator connects");
            for statement in [
                "CREATE SCHEMA IF NOT EXISTS platform",
                "CREATE SCHEMA IF NOT EXISTS wyrd",
                "SET search_path TO wyrd, platform, public",
            ] {
                sqlx::query(statement)
                    .execute(&mut *conn)
                    .await
                    .expect("migration bootstrap runs");
            }
            sqlx::migrate!("./migrations")
                .run_to(PRE_SYSTEM_PRINCIPAL_VERSION, &mut *conn)
                .await
                .expect("migrates through the version before SYSTEM");
            conn.close().await.expect("bootstrap connection closes");
        }
        let backfilled = DataTenantId::new_v7();
        insert_tenant(pool, backfilled, "system-backfill").await;
        migrate_under_lease(pool)
            .await
            .expect("the SYSTEM migration backfills");
        let (id, sub, act): (Uuid, Uuid, Uuid) = sqlx::query_as(
            "SELECT id, sub_principal_id, act_principal_id FROM wyrd.auth_service_accounts \
              WHERE principal_kind = 'system' AND data_tenant_id = $1",
        )
        .bind(backfilled.as_uuid())
        .fetch_one(pool)
        .await
        .expect("the backfill provisions SYSTEM");
        assert_eq!((sub, act), sentinel, "the backfill has no caller");
        assert_ne!(sub, id, "SYSTEM never creates itself");

        let fixture = wyrd_dev_fixtures::pg::PgFixture::start()
            .await
            .expect("fixture starts");
        let mut conn = fixture.tenant_conn().await.expect("tenant opens");
        let (_, sub, act) = system_creation(&mut conn).await;
        assert_eq!((sub, act), sentinel, "fixture seeding has no caller");
        drop(conn);

        let tenant = DataTenantId::new_v7();
        insert_tenant(
            &fixture.superuser_pool().expect("owner pool"),
            tenant,
            &format!("system-creator-{}", tenant.as_uuid().simple()),
        )
        .await;
        let operator = Attribution::new(
            PrincipalId::new(Uuid::now_v7()),
            PrincipalId::new(Uuid::now_v7()),
        );
        let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant opens");
        let first = provision_system_principal(&mut conn, operator)
            .await
            .expect("provisioning names its creator");
        conn.commit().await.expect("provisioning commits");
        let mut conn = fixture
            .tenant_conn_for(tenant)
            .await
            .expect("tenant reopens");
        let again = provision_system_principal(&mut conn, Attribution::unresolved())
            .await
            .expect("a retry provisions");
        assert_eq!(again, first, "a retry returns the same SYSTEM");
        assert_eq!(
            system_creation(&mut conn).await,
            (
                first,
                operator.sub_principal_id.as_uuid(),
                operator.act_principal_id.as_uuid()
            ),
            "the first creator is kept"
        );
    }

    /// Version immediately before the tenant human-connection migration.
    const PRE_HUMAN_CONNECTION_VERSION: i64 = 20_260_924_000_002;

    /// Version of the tenant human-connection migration under test.
    const HUMAN_CONNECTION_VERSION: i64 = 20_260_925_000_000;

    /// Create a fresh isolated database migrated exactly through
    /// [`PRE_HUMAN_CONNECTION_VERSION`], the schema an upgrading deployment
    /// holds when it first meets the human-connection migration.
    ///
    /// # Panics
    /// Panics when the database cannot be created or partially migrated.
    async fn pre_human_connection_database() -> UnmigratedDatabase {
        database_at(PRE_HUMAN_CONNECTION_VERSION).await
    }

    /// A fresh database migrated through `version`, as an earlier release
    /// left it.
    ///
    /// # Panics
    /// Panics when the database cannot be created or the set does not apply.
    pub(crate) async fn database_at(version: i64) -> UnmigratedDatabase {
        let database = UnmigratedDatabase::create()
            .await
            .expect("empty database creates");
        migrate_to(database.migrator_pool(), version).await;
        database
    }

    /// Migrate `pool`'s database through `version` and no further.
    ///
    /// # Panics
    /// Panics when the set does not apply.
    pub(crate) async fn migrate_to(pool: &PgPool, version: i64) {
        let mut conn = pool.acquire().await.expect("migrator connects");
        for statement in [
            "CREATE SCHEMA IF NOT EXISTS platform",
            "CREATE SCHEMA IF NOT EXISTS wyrd",
            "SET search_path TO wyrd, platform, public",
        ] {
            sqlx::query(statement)
                .execute(&mut *conn)
                .await
                .expect("migration bootstrap runs");
        }
        sqlx::migrate!("./migrations")
            .run_to(version, &mut *conn)
            .await
            .expect("migrates through the earlier version");
        conn.close().await.expect("bootstrap connection closes");
    }

    /// Insert one legacy Human trusted issuer as the previous release stored it.
    ///
    /// # Panics
    /// Panics when the insert fails.
    async fn insert_legacy_human_issuer(
        pool: &PgPool,
        tenant: DataTenantId,
        issuer_url: &str,
        client_auth: &str,
        client_secret_enc: Option<&[u8]>,
        default_roles: Value,
    ) {
        sqlx::query(
            "INSERT INTO wyrd.auth_trusted_issuers
             (data_tenant_id, issuer_url, jwks_uri, expected_audience, client_id,
              client_auth, claim_mapping, group_role_map, default_roles,
              principal_kind, jwks_ttl_secs, client_secret_enc)
         VALUES ($1, $2, $3, 'legacy-client', 'legacy-client', $4, $5, $6, $7,
                 'Human', 42, $8)",
        )
        .bind(tenant.as_uuid())
        .bind(issuer_url)
        .bind(format!("{issuer_url}/protocol/certs"))
        .bind(client_auth)
        .bind(serde_json::json!({"subject": "oid", "email": "upn", "groups": "roles"}))
        .bind(serde_json::json!({"platform-admins": ["admin"]}))
        .bind(default_roles)
        .bind(client_secret_enc)
        .execute(pool)
        .await
        .expect("legacy human issuer inserts");
    }

    /// Every trusted issuer row, as JSON, in a stable order.
    ///
    /// # Panics
    /// Panics when the query fails.
    async fn trusted_issuer_snapshot(pool: &PgPool) -> Vec<Value> {
        sqlx::query_scalar(
            "SELECT to_jsonb(t) FROM wyrd.auth_trusted_issuers t
              ORDER BY data_tenant_id, issuer_url",
        )
        .fetch_all(pool)
        .await
        .expect("trusted issuer snapshot reads")
    }

    /// Apply the human-connection migration to a staged database that must
    /// fail preflight, and prove the refusal names the tenant and a repair
    /// step, discloses no secret, and leaves the database unchanged.
    ///
    /// # Panics
    /// Panics when the migration succeeds or any unchanged-state assertion
    /// fails.
    async fn assert_preflight_refuses(
        pool: &PgPool,
        tenant: DataTenantId,
        secret: &[u8],
        reason: &str,
    ) {
        let before = trusted_issuer_snapshot(pool).await;
        let error = migrate_under_lease(pool)
            .await
            .expect_err("preflight refuses the upgrade");
        let message = error.to_string();
        assert!(
            message.contains(&tenant.as_uuid().to_string()),
            "refusal names the tenant: {message}"
        );
        assert!(
            message.contains("Repair:"),
            "refusal names a repair: {message}"
        );
        assert!(
            message.contains(reason),
            "refusal names the cause: {message}"
        );
        assert!(
            !message.contains(&String::from_utf8_lossy(secret).into_owned()),
            "refusal never carries the stored secret: {message}"
        );
        assert_eq!(
            trusted_issuer_snapshot(pool).await,
            before,
            "issuers unchanged"
        );
        assert_regclass_exists(pool, "wyrd.auth_human_connections", false).await;
        let applied: i64 =
            sqlx::query_scalar("SELECT count(*) FROM wyrd._sqlx_migrations WHERE version = $1")
                .bind(HUMAN_CONNECTION_VERSION)
                .fetch_one(pool)
                .await
                .expect("migration ledger reads");
        assert_eq!(applied, 0, "the refused migration is not recorded");
    }

    /// Upgrading onto tenant human connections moves legacy Human issuers
    /// exactly once, or refuses without changing anything.
    ///
    /// Each case runs on its own fresh database migrated only through the
    /// version before the new migration:
    ///   (a) a valid Human issuer with a custom claim mapping and JWKS TTL that
    ///       a workload binding references, plus a second tenant's unbound
    ///       `SecretPost` Human issuer: both become Active connections with
    ///       mapping, TTL, JWKS URI, and sealed secret preserved; the bound row
    ///       stays as a Workload issuer with its binding, the unbound row is
    ///       removed, and the table then refuses any Human row;
    ///   (b) a Human issuer with legacy default roles, and
    ///   (c) two Human issuers in one tenant: each preflight fails naming the
    ///       tenant and a repair step, leaking no secret, and leaving the old
    ///       schema and rows untouched;
    ///   (d) live legacy user and machine refresh rows: both stay live and
    ///       unbound, so rotation refuses them (runtime renewal under a bound
    ///       connection is covered by the refresh rotation tests).
    ///
    /// # Panics
    /// Panics when a pre-upgrade database or fixture row cannot be created,
    /// the valid upgrade fails or moves a field differently, the table still
    /// accepts a Human row, a refused upgrade changes state, or a legacy
    /// refresh row is not left live and unbound.
    #[tokio::test]
    async fn human_connection_upgrade_preflight() {
        let secret: &[u8] = b"sealed-legacy-client-secret";

        // (a) A valid upgrade.
        {
            let database = pre_human_connection_database().await;
            let pool = database.migrator_pool();
            let bound_tenant = DataTenantId::new_v7();
            let secret_tenant = DataTenantId::new_v7();
            insert_tenant(pool, bound_tenant, "upgrade-bound").await;
            insert_tenant(pool, secret_tenant, "upgrade-secret").await;
            let bound_issuer = "https://legacy-idp.example.com/bound";
            let secret_issuer = "https://legacy-idp.example.com/secret";
            insert_legacy_human_issuer(
                pool,
                bound_tenant,
                bound_issuer,
                "Public",
                None,
                serde_json::json!([]),
            )
            .await;
            insert_legacy_workload_binding(pool, bound_tenant, bound_issuer, "workload-subject")
                .await;
            insert_legacy_human_issuer(
                pool,
                secret_tenant,
                secret_issuer,
                "SecretPost",
                Some(secret),
                serde_json::json!([]),
            )
            .await;

            migrate_under_lease(pool)
                .await
                .expect("valid upgrade applies");

            let connections: Vec<wyrd_sql::row_types::auth::HumanConnectionRow> =
                sqlx::query_as("SELECT * FROM wyrd.auth_human_connections ORDER BY issuer_url")
                    .fetch_all(pool)
                    .await
                    .expect("connections read");
            assert_eq!(
                connections.len(),
                2,
                "each Human issuer becomes one connection"
            );
            for row in &connections {
                assert_eq!(row.state, "Active");
                assert_eq!(row.revision, 1);
                assert_eq!(
                    row.claim_mapping,
                    serde_json::json!({"subject": "oid", "email": "upn", "groups": "roles"}),
                    "claim mapping is preserved"
                );
                assert_eq!(
                    row.group_role_map,
                    serde_json::json!({"platform-admins": ["admin"]})
                );
                assert_eq!(row.jwks_ttl_secs, 42, "JWKS TTL is preserved");
                assert_eq!(
                    row.jwks_uri.as_deref(),
                    Some(format!("{}/protocol/certs", row.issuer_url).as_str())
                );
                if row.data_tenant_id == bound_tenant.as_uuid() {
                    assert_eq!(row.issuer_url, bound_issuer);
                    assert_eq!(row.client_auth, "Public");
                    assert!(row.client_secret_enc.is_none());
                } else {
                    assert_eq!(row.data_tenant_id, secret_tenant.as_uuid());
                    assert_eq!(row.client_auth, "SecretPost");
                    assert_eq!(
                        row.client_secret_enc.as_deref(),
                        Some(secret),
                        "sealed secret moves intact"
                    );
                }
            }

            let issuers: Vec<(Uuid, String, String)> = sqlx::query_as(
                "SELECT data_tenant_id, issuer_url, principal_kind
                   FROM wyrd.auth_trusted_issuers ORDER BY issuer_url",
            )
            .fetch_all(pool)
            .await
            .expect("issuers read");
            assert_eq!(
                issuers,
                vec![(
                    bound_tenant.as_uuid(),
                    bound_issuer.to_owned(),
                    "Workload".to_owned()
                )],
                "the bound issuer stays as Workload; the unbound one is removed"
            );
            let bindings: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM wyrd.auth_workload_bindings WHERE issuer_url = $1",
            )
            .bind(bound_issuer)
            .fetch_one(pool)
            .await
            .expect("bindings read");
            assert_eq!(
                bindings, 0,
                "the stable-account baseline drops every Card-version workload binding"
            );
            let refused =
                sqlx::query("UPDATE wyrd.auth_trusted_issuers SET principal_kind = 'Human'")
                    .execute(pool)
                    .await;
            assert!(refused.is_err(), "trusted issuers hold workload trust only");
        }

        // (b) Legacy default roles are refused.
        {
            let database = pre_human_connection_database().await;
            let pool = database.migrator_pool();
            let tenant = DataTenantId::new_v7();
            insert_tenant(pool, tenant, "upgrade-default-roles").await;
            insert_legacy_human_issuer(
                pool,
                tenant,
                "https://legacy-idp.example.com/roles",
                "SecretBasic",
                Some(secret),
                serde_json::json!(["editor"]),
            )
            .await;
            assert_preflight_refuses(pool, tenant, secret, "default roles").await;
        }

        // (c) Two Human issuers in one tenant are refused.
        {
            let database = pre_human_connection_database().await;
            let pool = database.migrator_pool();
            let tenant = DataTenantId::new_v7();
            insert_tenant(pool, tenant, "upgrade-two-humans").await;
            for issuer in [
                "https://legacy-idp.example.com/one",
                "https://legacy-idp.example.com/two",
            ] {
                insert_legacy_human_issuer(
                    pool,
                    tenant,
                    issuer,
                    "SecretBasic",
                    Some(secret),
                    serde_json::json!([]),
                )
                .await;
            }
            assert_preflight_refuses(pool, tenant, secret, "2 Human trusted issuers").await;
        }

        // (d) A legacy user refresh row has no login-connection provenance, so
        // the login-binding migration revokes it; a machine row stays live.
        {
            let database = pre_human_connection_database().await;
            let pool = database.migrator_pool();
            let tenant = DataTenantId::new_v7();
            insert_tenant(pool, tenant, "upgrade-legacy-refresh").await;
            insert_legacy_human_issuer(
                pool,
                tenant,
                "https://legacy-idp.example.com/refresh",
                "Public",
                None,
                serde_json::json!([]),
            )
            .await;
            let user_id = Uuid::now_v7();
            let (legacy_row, machine_row) = (Uuid::now_v7(), Uuid::now_v7());
            for (id, kind, hash) in [
                (legacy_row, "user", "legacy-user-hash"),
                (machine_row, "service", "legacy-machine-hash"),
            ] {
                sqlx::query(
                    "INSERT INTO wyrd.auth_refresh_tokens
                     (id, data_tenant_id, principal_kind, principal_id, token_hash, expires_at)
                     VALUES ($1, $2, $3, $4, $5, now() + interval '1 hour')",
                )
                .bind(id)
                .bind(tenant.as_uuid())
                .bind(kind)
                .bind(user_id)
                .bind(hash)
                .execute(pool)
                .await
                .expect("legacy refresh row inserts");
            }

            migrate_under_lease(pool).await.expect("upgrade applies");

            let rows: Vec<(Uuid, Option<Uuid>, Option<String>)> = sqlx::query_as(
                "SELECT id, human_connection_id, revoked_reason
                   FROM wyrd.auth_refresh_tokens ORDER BY principal_kind DESC",
            )
            .fetch_all(pool)
            .await
            .expect("refresh rows read");
            assert_eq!(
                rows,
                vec![
                    (
                        legacy_row,
                        None,
                        Some("login_connection_unbound".to_owned())
                    ),
                    (machine_row, None, None)
                ],
                "the unbound user row is revoked and the machine row stays live"
            );
        }
    }

    /// Every tenant-owned object the versioned-binding upgrade must keep, as
    /// JSON in a stable order: Cards, bindings, roles, grants, keys,
    /// executions and dispatches, without the columns the upgrade adds.
    ///
    /// # Panics
    /// Panics when a read fails.
    async fn versioned_binding_snapshot(pool: &PgPool) -> Vec<Value> {
        sqlx::query_scalar(
            "SELECT r.body
               FROM (SELECT 1 AS n, card_uid AS id, to_jsonb(c) AS body FROM wyrd.cards c
                     UNION ALL SELECT 2, binding_id, to_jsonb(b) FROM wyrd.verification_bindings b
                     UNION ALL SELECT 3, id, to_jsonb(o) FROM wyrd.auth_roles o
                     UNION ALL SELECT 4, id, to_jsonb(g) FROM wyrd.auth_role_bindings g
                     UNION ALL SELECT 5, id, to_jsonb(k) FROM wyrd.auth_api_keys k
                     UNION ALL SELECT 6, execution_id, to_jsonb(e) FROM wyrd.verifier_executions e
                     UNION ALL SELECT 7, dispatch_id,
                               to_jsonb(d) - 'channel' - 'destination_id' - 'destination_name'
                                   - 'destination_revision' - 'message_source'
                          FROM wyrd.operator_dispatches d) r
              ORDER BY r.n, r.id",
        )
        .fetch_all(pool)
        .await
        .expect("snapshot reads")
    }

    /// The versioned-binding upgrade refuses each live object this release
    /// cannot serve, changing nothing and naming the object, and otherwise
    /// keeps every selected version, job, grant and retained record exactly.
    ///
    /// One earlier-release tenant holds two versions of an Agent with inline
    /// schedules, their bindings, an unfinished execution, a tenant role with
    /// its scoped grant and a live key, a deleted Operator Card, the delivered
    /// dispatch that Card sent, and an HTTP body carrying data shaped like a
    /// retired reference, which is no reference. Each refusal adds one retired object to that
    /// state and removes it again; the final run upgrades.
    ///
    /// # Panics
    /// Panics when seeding fails, a retired object is accepted, a refusal
    /// changes state or does not name its cause, or the accepted upgrade
    /// loses or rewrites a retained row or admits a retired one afterwards.
    #[tokio::test]
    async fn versioned_binding_upgrade_refuses_retired_state_and_preserves_the_rest() {
        let database = database_at(PRE_VERSIONED_BINDING_VERSION).await;
        let pool = database.migrator_pool();
        let tenant = DataTenantId::new_v7();
        insert_tenant(pool, tenant, "upgrade-bindings").await;
        let seed = SUPPORTED_STATE.replace(":tenant", &format!("'{}'", tenant.as_uuid()));
        sqlx::raw_sql(sqlx::AssertSqlSafe(seed))
            .execute(pool)
            .await
            .expect("earlier-release state seeds");
        let accepted: Vec<Value> =
            sqlx::query_scalar("SELECT authority FROM wyrd.verifier_executions")
                .fetch_all(pool)
                .await
                .expect("accepted authority reads");
        assert_eq!(accepted.len(), 2);
        for stored in accepted {
            let decoded: AcceptedAuthority =
                serde_json::from_value(stored.clone()).expect("the seed is accepted authority");
            assert_eq!(
                serde_json::to_value(decoded).expect("authority serializes"),
                stored,
                "the seed is stored as a server stores it"
            );
        }
        let before = versioned_binding_snapshot(pool).await;

        for (cause, seed, undo) in RETIRED_STATE {
            let statement = seed.replace(":tenant", &format!("'{}'", tenant.as_uuid()));
            sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
                .execute(pool)
                .await
                .unwrap_or_else(|error| panic!("{cause} seeds: {error}"));
            let staged = versioned_binding_snapshot(pool).await;
            let message = migrate_under_lease(pool)
                .await
                .expect_err("retired state refuses the upgrade")
                .to_string();
            assert!(message.contains(cause), "{cause}: {message}");
            assert!(
                message.contains(&tenant.as_uuid().to_string()),
                "{cause}: the refusal names the tenant: {message}"
            );
            assert_eq!(
                versioned_binding_snapshot(pool).await,
                staged,
                "{cause}: a refused upgrade changes nothing"
            );
            assert_regclass_exists(pool, "wyrd.destinations", false).await;
            sqlx::raw_sql(*undo)
                .execute(pool)
                .await
                .unwrap_or_else(|error| panic!("{cause} is removed: {error}"));
            assert_eq!(versioned_binding_snapshot(pool).await, before, "{cause}");
        }

        migrate_to(pool, PRE_VERIFICATION_PROGRESS_VERSION).await;
        let tenant_owned = |rows: Vec<Value>| -> Vec<Value> {
            rows.into_iter()
                .filter(|row| row["builtin"] != Value::Bool(true))
                .collect()
        };
        assert_eq!(
            tenant_owned(versioned_binding_snapshot(pool).await),
            tenant_owned(before),
            "versions, jobs, grants and history survive unchanged"
        );
        migrate_under_lease(pool)
            .await
            .expect_err("a populated queue is never given invented history");
        assert_regclass_exists(pool, "wyrd.verification_queue", false).await;
        let viewer: Value = sqlx::query_scalar(
            "SELECT permissions FROM wyrd.auth_roles WHERE builtin AND name = 'viewer'",
        )
        .fetch_one(pool)
        .await
        .expect("built-in role reads");
        assert_eq!(
            viewer,
            serde_json::json!([
                { "resource": "cards", "action": "read" },
                { "resource": "destinations", "action": "read" },
                { "resource": "connections", "action": "read" },
            ]),
            "a built-in role trades retired operations for the ones that replace them"
        );
        for (cause, seed, _) in RETIRED_STATE
            .iter()
            .filter(|(cause, ..)| cause.starts_with("Card Trigger") || cause.starts_with("role "))
        {
            let statement = seed.replace(":tenant", &format!("'{}'", tenant.as_uuid()));
            sqlx::raw_sql(sqlx::AssertSqlSafe(statement))
                .execute(pool)
                .await
                .expect_err(cause);
        }
    }

    #[tokio::test]
    /// The full migration set applies to an empty database and applying it
    /// again is a no-op, so a redeploy cannot half-apply schema.
    ///
    /// # Panics
    ///
    /// Panics when a database DSN is missing or malformed, the owner pool
    /// cannot connect, either migration run fails, a required relation is
    /// missing or a retired one exists, or the platform resolver,
    /// `current_tenant` parallel safety, or `auth_%`, `github_%`,
    /// `code_review_%`, and `gateway_batch%` RLS metadata differ from the
    /// baseline.
    async fn migrations_apply_and_are_idempotent() {
        let url = database_url();

        let store = owner_pool(&url).await.expect("connects to postgres");

        migrate_under_lease(store.pool())
            .await
            .expect("first migration run succeeds");
        migrate_under_lease(store.pool())
            .await
            .expect("second migration run is idempotent");

        let pool = store.pool();
        assert_regclass_exists(pool, "wyrd._sqlx_migrations", true).await;
        assert_regclass_exists(pool, "platform._sqlx_migrations", false).await;
        assert_regclass_exists(pool, "public._sqlx_migrations", false).await;
        assert_regclass_exists(pool, "platform.tenants", true).await;
        // The pre-principal platform identity model is retired; administrative
        // identity is principals, credentials, and grants.
        assert_regclass_exists(pool, "platform.users", false).await;
        assert_regclass_exists(pool, "platform.roles", false).await;
        assert_regclass_exists(pool, "platform.user_roles", false).await;
        assert_regclass_exists(pool, "platform.api_keys", false).await;
        assert_regclass_exists(pool, "platform.principals", true).await;
        assert_regclass_exists(pool, "platform.credentials", true).await;
        assert_regclass_exists(pool, "platform.principal_grants", true).await;
        // The greenfield baseline has one audit authority: the tenant's
        // retained Bifrost table `bifrost.system.audit_log`.
        assert_regclass_exists(pool, "platform.audit_log", false).await;
        assert_regclass_exists(pool, "wyrd.auth_users", true).await;
        assert_regclass_exists(pool, "wyrd.auth_user_identities", true).await;
        assert_regclass_exists(pool, "wyrd.auth_login_state", true).await;
        assert_regclass_exists(pool, "wyrd.auth_refresh_tokens", true).await;
        assert_regclass_exists(pool, "wyrd.auth_trusted_issuers", true).await;
        assert_regclass_exists(pool, "wyrd.auth_workload_bindings", true).await;
        assert_regclass_exists(pool, "wyrd.auth_human_connections", true).await;
        assert_regclass_exists(pool, "wyrd.auth_browser_sessions", true).await;
        assert_regclass_exists(pool, "wyrd.auth_device_authorizations", true).await;

        assert_platform_resolver_shape(pool).await;
        assert_current_tenant_parallel_restricted(pool).await;
        assert_rls_metadata(
            pool,
            "auth_%",
            &[
                "auth_api_keys",
                "auth_authorization_revisions",
                "auth_browser_sessions",
                "auth_device_authorizations",
                "auth_group_memberships",
                "auth_groups",
                "auth_human_connections",
                "auth_login_policies",
                "auth_login_state",
                "auth_password_attempts",
                "auth_password_resets",
                "auth_refresh_tokens",
                "auth_role_bindings",
                "auth_roles",
                "auth_service_accounts",
                "auth_trusted_issuers",
                "auth_user_contacts",
                "auth_user_identities",
                "auth_user_invitations",
                "auth_users",
                "auth_workload_bindings",
            ],
        )
        .await;
        assert_regclass_exists(pool, "wyrd.github_installations", true).await;
        assert_rls_metadata(pool, "github_%", &["github_installations"]).await;
        assert_rls_metadata(
            pool,
            "code_review_%",
            &[
                "code_review_contexts",
                "code_review_snapshot_pointers",
                "code_review_snapshot_records",
            ],
        )
        .await;
        assert_rls_metadata(
            pool,
            "gateway_batch%",
            &["gateway_batch_files", "gateway_batches"],
        )
        .await;
        assert_rls_metadata(
            pool,
            "verification_finding_%",
            &["verification_finding_feedback"],
        )
        .await;
    }

    /// The leased sequence installs producer-owned verification state on an
    /// empty store once. Before it a server refuses to start. After it the
    /// queue has lost what each producer decided with, one completion function
    /// remains beside lease renewal and the queue's own triggers, and every
    /// new table forces its tenant policy, keys on the tenant first and is
    /// granted as its neighbours are. Readiness refuses a new table that stops
    /// forcing its policy.
    ///
    /// # Panics
    /// Panics when the migration fails or repeats, an object is missing, left
    /// over or differently granted, or readiness accepts either wrong schema.
    #[tokio::test]
    async fn verification_retirement_installs_producer_owned_state_once() {
        const TABLES: [&str; 3] = [
            "verification_group_selections",
            "verification_pr_members",
            "verification_submission_keys",
        ];
        let database = database_at(VERIFICATION_PROGRESS_VERSION).await;
        let pool = database.migrator_pool();
        let owner = OperatorPool::from(pool.clone());
        let unready = |result| matches!(result, Err(SqlError::SchemaNotReady { .. }));
        assert!(unready(wyrd_sql::verify_schema(&owner).await), "too early");

        migrate_under_lease(pool).await.expect("the store migrates");
        let ledger = async || {
            sqlx::query_scalar::<_, Value>(
                "SELECT to_jsonb(m) FROM wyrd._sqlx_migrations m ORDER BY version",
            )
            .fetch_all(pool)
            .await
            .expect("the ledger reads")
        };
        let first = ledger().await;
        let applied = first
            .iter()
            .filter(|row| row["description"] == "verification retirement")
            .collect::<Vec<_>>();
        assert!(
            matches!(applied[..], [row] if row["success"] == true),
            "{applied:?}"
        );
        migrate_under_lease(pool).await.expect("a rerun succeeds");
        assert_eq!(ledger().await, first, "a rerun changes nothing");

        let names = async |sql: &'static str| {
            sqlx::query_scalar::<_, String>(sql)
                .fetch_all(pool)
                .await
                .expect("the catalog reads")
        };
        assert_eq!(
            names(
                "SELECT column_name::text FROM information_schema.columns
                  WHERE table_schema = 'wyrd' AND table_name = 'verification_queue'
                    AND (column_name ~ '^(pr_|pull_request)' OR column_name IN (
                         'idempotency_key', 'request_sha256', 'group_snapshot_sha256',
                         'group_verdict'))"
            )
            .await,
            Vec::<String>::new(),
            "the queue keeps no producer's decision"
        );
        assert_eq!(
            names(
                "SELECT indexrelid::regclass::text FROM pg_index
                  WHERE indrelid = 'wyrd.verification_queue'::regclass
                    AND pg_get_indexdef(indexrelid) ~ 'origin|observation|input_record'
                 UNION ALL
                 SELECT conname::text FROM pg_constraint
                  WHERE conrelid = 'wyrd.verification_queue'::regclass
                    AND pg_get_constraintdef(oid) ~ 'origin'
                 UNION ALL
                 SELECT conname::text FROM pg_constraint
                  WHERE conrelid = 'wyrd.operator_dispatches'::regclass
                    AND confrelid = 'wyrd.verification_queue'::regclass"
            )
            .await,
            Vec::<String>::new(),
            "no rule of the queue depends on a producer, nor a dispatch on its job"
        );
        assert_eq!(
            names(
                "SELECT proname || '(' || pg_get_function_identity_arguments(oid) || ')'
                   FROM pg_proc WHERE pronamespace = 'wyrd'::regnamespace
                    AND proname IN ('complete_verifier_executions', 'renew_verifier_leases')
                  ORDER BY proname"
            )
            .await,
            [
                "complete_verifier_executions(p_executions uuid[], p_tokens uuid[], p_results uuid[])",
                "renew_verifier_leases(p_tokens uuid[], p_lease_ms bigint, p_renew_under_ms bigint)",
            ]
        );
        assert_eq!(
            names(
                "SELECT tgname::text FROM pg_trigger
                  WHERE tgrelid = 'wyrd.verification_queue'::regclass AND NOT tgisinternal
                  ORDER BY tgname"
            )
            .await,
            [
                "verification_queue_advance_lifecycle",
                "verifier_executions_notify_cancelled",
            ],
            "lifecycles advance and cancellation is announced"
        );
        let mut indexes = names(
            "SELECT regexp_replace(pg_get_indexdef(indexrelid),
                        '^CREATE (UNIQUE )?INDEX \\S+ ON wyrd\\.(\\S+) USING btree ', '\\1\\2 ')
               FROM pg_index WHERE indrelid::regclass::text ~
                    'verification_(group_selections|pr_members|submission_keys)$'",
        )
        .await;
        indexes.sort_unstable();
        assert_eq!(
            indexes,
            [
                "UNIQUE verification_group_selections (data_tenant_id, binding_id, group_id) \
                 WHERE (baseline_verdict IS NOT NULL)",
                "UNIQUE verification_group_selections \
                 (data_tenant_id, binding_id, group_id, selection_sha256)",
                "UNIQUE verification_group_selections (data_tenant_id, execution_id)",
                "UNIQUE verification_pr_members (data_tenant_id, execution_id)",
                "UNIQUE verification_pr_members (data_tenant_id, generation, binding_id)",
                "UNIQUE verification_submission_keys \
                 (data_tenant_id, sub_principal_id, act_principal_id, idempotency_key)",
                "verification_pr_members (data_tenant_id, host, repository_id, pr_number, \
                 observed_at, binding_id)",
                "verification_pr_members (data_tenant_id, host, repository_id, pr_number, \
                 request_key, binding_id) WHERE (request_key IS NOT NULL)",
                "verification_pr_members (data_tenant_id, host, repository_id, pr_number, \
                 verifier_name, verifier_card_uid, observed_at) WHERE source_extracted",
                "verification_pr_members (data_tenant_id, observed_at, execution_id) \
                 WHERE (deactivated_at IS NULL)",
                "verification_submission_keys (data_tenant_id, execution_id)",
            ]
        );
        assert_eq!(
            names(
                "SELECT DISTINCT coalesce(relacl::text, 'owner only') FROM pg_class
                  WHERE relnamespace = 'wyrd'::regnamespace AND relname IN (
                        'verification_queue', 'verification_group_selections',
                        'verification_pr_members', 'verification_submission_keys')"
            )
            .await
            .len(),
            1,
            "a new table is granted as the queue is"
        );
        assert_eq!(
            names(
                "SELECT DISTINCT coalesce(proacl::text, 'default') || prosecdef FROM pg_proc
                  WHERE pronamespace = 'wyrd'::regnamespace
                    AND proname IN ('complete_verifier_executions', 'renew_verifier_leases')"
            )
            .await
            .len(),
            1,
            "completion is granted as renewal is"
        );
        for table in TABLES {
            assert_rls_metadata(pool, table, &[table]).await;
            let force = |clause: &str| {
                sqlx::AssertSqlSafe(format!(
                    "ALTER TABLE wyrd.{table} {clause} ROW LEVEL SECURITY"
                ))
            };
            wyrd_sql::verify_schema(&owner).await.expect("ready");
            let bypass = sqlx::query(force("NO FORCE")).execute(pool).await;
            bypass.expect("the policy stops applying");
            assert!(unready(wyrd_sql::verify_schema(&owner).await), "{table}");
            let forced = sqlx::query(force("FORCE")).execute(pool).await;
            forced.expect("the policy applies again");
        }
    }

    /// A store whose queue still holds an earlier release's work is refused,
    /// though it has no dispatch: a submission's key and digest stay on its
    /// job, no producer-owned table appears and the ledger does not move, so a
    /// retry under the earlier release still finds the execution. Emptying the
    /// queue lets the same store migrate.
    ///
    /// # Panics
    /// Panics when the store migrates, the refusal changes anything or does
    /// not name the tenant and table, or the emptied store is refused.
    #[tokio::test]
    async fn verification_retirement_refuses_a_populated_queue_without_dispatches() {
        let database = database_at(VERIFICATION_PROGRESS_VERSION).await;
        let pool = database.migrator_pool();
        let tenant = DataTenantId::new_v7();
        insert_tenant(pool, tenant, "populated-queue").await;
        let card = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash,
                                     status, sub_principal_id, act_principal_id)
             VALUES ($2, $1, 'Verifier', 'drift', '1.0.0', '{}', 'h', 'active', $2, $2)",
        )
        .bind(tenant.as_uuid())
        .bind(card)
        .execute(pool)
        .await
        .expect("a Card seeds");
        sqlx::query(
            "INSERT INTO wyrd.verification_queue (
                 execution_id, data_tenant_id, verifier_card_uid, verifier_version, card_uid,
                 origin, sub_principal_id, act_principal_id, authority, idempotency_key,
                 request_sha256, accepted_revision, accepted_digest, status, max_attempts,
                 next_attempt_at, admission_at, created_at, updated_at)
             VALUES (wyrd.uuid_v7(), $1, $2, '1.0.0', $2,
                     'manual', $1, $1, '{}', 'retry-me', sha256('request'), 0,
                     sha256('input'), 'pending', 3, now(), now(), now(), now())",
        )
        .bind(tenant.as_uuid())
        .bind(card)
        .execute(pool)
        .await
        .expect("a keyed submission seeds");
        let stored = async || {
            sqlx::query_as::<_, (Value, Value)>(
                "SELECT (SELECT jsonb_agg(to_jsonb(q)) FROM wyrd.verification_queue q),
                        (SELECT jsonb_agg(to_jsonb(m) ORDER BY version)
                           FROM wyrd._sqlx_migrations m)",
            )
            .fetch_one(pool)
            .await
            .expect("the store reads")
        };
        let before = stored().await;
        assert_eq!(before.0[0]["idempotency_key"], "retry-me");

        let message = migrate_under_lease(pool)
            .await
            .expect_err("a populated queue refuses the migration")
            .to_string();
        for named in [&tenant.to_string(), "wyrd.verification_queue", "Repair:"] {
            assert!(message.contains(named), "{named}: {message}");
        }
        assert_eq!(stored().await, before, "a refused store is unchanged");
        assert_regclass_exists(pool, "wyrd.verification_submission_keys", false).await;

        sqlx::query("DELETE FROM wyrd.verification_queue")
            .execute(pool)
            .await
            .expect("the queue empties");
        migrate_under_lease(pool)
            .await
            .expect("an empty store migrates");
    }

    /// Migrations leave a unique index on refresh-token hashes that includes
    /// the tenant, so one tenant's stored hash never blocks another's.
    ///
    /// # Panics
    /// Panics when a database DSN is missing or malformed, Postgres or the
    /// migrations fail, or the unique index is absent.
    #[tokio::test]
    async fn refresh_token_hash_unique_constraint_exists() {
        let url = database_url();

        let store = owner_pool(&url).await.expect("connects to postgres");
        migrate_under_lease(store.pool())
            .await
            .expect("migrations apply");

        let row: (bool,) = sqlx::query_as(
            "SELECT EXISTS (
            SELECT 1 FROM pg_indexes
            WHERE schemaname = 'wyrd'
              AND tablename = 'auth_refresh_tokens'
              AND indexname = 'auth_refresh_tokens_token_hash'
              AND indexdef LIKE '%UNIQUE%'
              AND indexdef LIKE '%data_tenant_id%'
              AND indexdef LIKE '%token_hash%'
        )",
        )
        .fetch_one(store.pool())
        .await
        .expect("index query succeeds");

        assert!(
            row.0,
            "auth_refresh_tokens_token_hash unique index must exist on (data_tenant_id, token_hash)"
        );
    }

    /// Refresh-token hash uniqueness is enforced per tenant: a second token
    /// with the same hash is refused in its own tenant and accepted in another.
    ///
    /// # Panics
    /// Panics when a database DSN is missing or malformed, Postgres or the
    /// migrations fail, a fixture row cannot be written or removed, the same-
    /// tenant duplicate is accepted, or the other tenant's token is refused.
    #[tokio::test]
    async fn duplicate_refresh_token_hash_rejected_within_tenant_only() {
        let url = database_url();

        let store = owner_pool(&url).await.expect("connects to postgres");
        migrate_under_lease(store.pool())
            .await
            .expect("migrations apply");

        let pool = store.pool();
        let tenant_a = DataTenantId::new_v7();
        let tenant_b = DataTenantId::new_v7();
        let suffix = tenant_a.to_string();
        let user_a = Uuid::now_v7();
        let user_b = Uuid::now_v7();
        let token_a = Uuid::now_v7();
        let token_b = Uuid::now_v7();
        let token_c = Uuid::now_v7();
        let token_hash = format!("hash-collision-{suffix}");

        insert_tenant(pool, tenant_a, &format!("test-a-{suffix}")).await;
        insert_tenant(pool, tenant_b, &format!("test-b-{suffix}")).await;
        insert_auth_user(pool, tenant_a, user_a, "a").await;
        insert_auth_user(pool, tenant_b, user_b, "b").await;

        insert_refresh_token(pool, tenant_a, token_a, user_a, &token_hash)
            .await
            .expect("first same-tenant token inserts");

        let duplicate_same_tenant =
            insert_refresh_token(pool, tenant_a, token_b, user_a, &token_hash).await;
        assert!(
            duplicate_same_tenant.is_err(),
            "duplicate token_hash in the same tenant must be rejected"
        );

        insert_refresh_token(pool, tenant_b, token_c, user_b, &token_hash)
            .await
            .expect("same token_hash under a different tenant inserts");

        cleanup_refresh_token_test_rows(pool, tenant_a, tenant_b)
            .await
            .expect("test rows clean up");
    }

    /// An OIDC user whose provider supplies no email is stored without one, and
    /// an email set later reads back, all through the tenant login.
    ///
    /// # Panics
    /// Panics when a database DSN is missing or malformed, Postgres or the
    /// migrations fail, a write or read fails, or the stored email differs from
    /// what was written.
    #[tokio::test]
    async fn nullable_oidc_user_email_roundtrips() {
        let migrator_url = database_url();
        let app_url = app_database_url();

        let store = owner_pool(&migrator_url).await.expect("migrator connects");
        migrate_under_lease(store.pool())
            .await
            .expect("migrations apply");
        let app_pool = build_app_pool(&app_url).await.expect("app pool connects");

        let tenant = DataTenantId::new_v7();
        let suffix = tenant.as_uuid().to_string();
        let user_id = Uuid::now_v7();
        insert_tenant(store.pool(), tenant, &format!("oidc-user-{suffix}")).await;

        let mut conn = TenantConn::acquire(&app_pool, tenant)
            .await
            .expect("tenant conn acquired");
        insert_user(&mut conn, user_id, None, "oidc", None)
            .await
            .expect("null email user inserts");
        conn.commit().await.expect("insert commits");

        let mut conn = TenantConn::acquire(&app_pool, tenant)
            .await
            .expect("tenant conn acquired");
        let row = user_by_id(&mut conn, user_id)
            .await
            .expect("user lookup succeeds")
            .expect("user exists");
        assert!(row.email.is_none());

        let mut conn = TenantConn::acquire(&app_pool, tenant)
            .await
            .expect("tenant conn acquired");
        sqlx::query(
            "UPDATE wyrd.auth_users
            SET email = $1
          WHERE data_tenant_id = wyrd.current_tenant()
            AND id = $2",
        )
        .bind("present@example.com")
        .bind(user_id)
        .execute(&mut **conn.transaction())
        .await
        .expect("user email updates");
        conn.commit().await.expect("update commits");

        let mut conn = TenantConn::acquire(&app_pool, tenant)
            .await
            .expect("tenant conn acquired");
        let row = user_by_id(&mut conn, user_id)
            .await
            .expect("user lookup succeeds")
            .expect("row exists");
        assert_eq!(row.id, user_id);
        assert_eq!(row.email.as_deref(), Some("present@example.com"));

        cleanup_auth_test_rows(store.pool(), &[tenant])
            .await
            .expect("test rows clean up");
    }

    /// A federated identity resolves to the user it was linked to, and one
    /// tenant cannot link an identity to another tenant's user.
    ///
    /// # Panics
    /// Panics when a database DSN is missing or malformed, Postgres or the
    /// migrations fail, a write or read fails, the identity resolves to another
    /// user, or the cross-tenant link is not refused by a database error.
    #[tokio::test]
    async fn federated_identity_roundtrips_and_rejects_cross_tenant_user_id() {
        let migrator_url = database_url();
        let app_url = app_database_url();

        let store = owner_pool(&migrator_url).await.expect("migrator connects");
        migrate_under_lease(store.pool())
            .await
            .expect("migrations apply");
        let app_pool = build_app_pool(&app_url).await.expect("app pool connects");

        let tenant_a = DataTenantId::new_v7();
        let tenant_b = DataTenantId::new_v7();
        let suffix = tenant_a.as_uuid().to_string();
        let user_a = Uuid::now_v7();
        let user_b = Uuid::now_v7();
        let issuer = "https://idp.example.com/realms/acme";

        insert_tenant(store.pool(), tenant_a, &format!("id-a-{suffix}")).await;
        insert_tenant(store.pool(), tenant_b, &format!("id-b-{suffix}")).await;

        let mut conn = TenantConn::acquire(&app_pool, tenant_a)
            .await
            .expect("tenant A conn acquired");
        insert_user(
            &mut conn,
            user_a,
            Some("tenant-a@example.com"),
            "oidc",
            None,
        )
        .await
        .expect("tenant A user inserts");
        upsert_user_identity(&mut conn, issuer, "sub-a", user_a)
            .await
            .expect("identity upserts");
        conn.commit().await.expect("tenant A commit succeeds");

        let mut conn = TenantConn::acquire(&app_pool, tenant_a)
            .await
            .expect("tenant A conn acquired");
        let looked_up = user_id_by_identity(&mut conn, issuer, "sub-a")
            .await
            .expect("identity lookup succeeds");
        assert_eq!(looked_up, Some(user_a));

        let mut conn = TenantConn::acquire(&app_pool, tenant_b)
            .await
            .expect("tenant B conn acquired");
        insert_user(
            &mut conn,
            user_b,
            Some("tenant-b@example.com"),
            "oidc",
            None,
        )
        .await
        .expect("tenant B user inserts");
        conn.commit().await.expect("tenant B commit succeeds");

        let mut conn = TenantConn::acquire(&app_pool, tenant_a)
            .await
            .expect("tenant A conn acquired");
        let error = upsert_user_identity(&mut conn, issuer, "sub-foreign", user_b)
            .await
            .expect_err("cross-tenant user id should fail");
        assert!(matches!(error, sqlx::Error::Database(_)));

        cleanup_auth_test_rows(store.pool(), &[tenant_a, tenant_b])
            .await
            .expect("test rows clean up");
    }

    /// `platform.resolve_tenant_by_slug` returns the tenant of an active slug
    /// and NULL for a suspended or unknown one, so routing cannot tell the two
    /// apart.
    ///
    /// # Panics
    /// Panics when a database DSN is missing or malformed, Postgres or the
    /// migrations fail, a fixture row cannot be written or removed, or any slug
    /// resolves differently.
    #[tokio::test]
    async fn resolve_tenant_by_slug_behavioral_contract() {
        let url = database_url();

        let store = owner_pool(&url).await.expect("connects to postgres");
        migrate_under_lease(store.pool())
            .await
            .expect("migrations apply");

        let pool = store.pool();
        let active_id = DataTenantId::new_v7();
        let suspended_id = DataTenantId::new_v7();
        let active_slug = format!("rslv-act-{}", active_id.as_uuid());
        let suspended_slug = format!("rslv-sus-{}", suspended_id.as_uuid());

        sqlx::query(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
         VALUES ($1, $2, 'Resolver Active', 'active')",
        )
        .bind(active_id.as_uuid())
        .bind(&active_slug)
        .execute(pool)
        .await
        .expect("active tenant inserts");

        sqlx::query(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
         VALUES ($1, $2, 'Resolver Suspended', 'suspended')",
        )
        .bind(suspended_id.as_uuid())
        .bind(&suspended_slug)
        .execute(pool)
        .await
        .expect("suspended tenant inserts");

        let active: (Option<String>,) =
            sqlx::query_as("SELECT CAST(platform.resolve_tenant_by_slug($1) AS TEXT)")
                .bind(&active_slug)
                .fetch_one(pool)
                .await
                .expect("resolver query succeeds for active slug");
        assert_eq!(
            active.0.as_deref(),
            Some(active_id.as_uuid().to_string().as_str()),
            "active slug must resolve to its UUID"
        );

        let suspended: (Option<String>,) =
            sqlx::query_as("SELECT CAST(platform.resolve_tenant_by_slug($1) AS TEXT)")
                .bind(&suspended_slug)
                .fetch_one(pool)
                .await
                .expect("resolver query succeeds for suspended slug");
        assert_eq!(suspended.0, None, "suspended slug must resolve to NULL");

        let missing: (Option<String>,) =
            sqlx::query_as("SELECT CAST(platform.resolve_tenant_by_slug($1) AS TEXT)")
                .bind("no-such-slug-wyrd-test")
                .fetch_one(pool)
                .await
                .expect("resolver query succeeds for missing slug");
        assert_eq!(missing.0, None, "missing slug must resolve to NULL");

        sqlx::query("DELETE FROM platform.tenants WHERE data_tenant_id IN ($1, $2)")
            .bind(active_id.as_uuid())
            .bind(suspended_id.as_uuid())
            .execute(pool)
            .await
            .expect("resolver test tenant cleanup succeeds");
    }

    /// Forced row-level security confines the tenant login: an unfiltered read
    /// of `wyrd.auth_users` returns only the bound tenant's rows.
    ///
    /// # Panics
    /// Panics when a database DSN is missing or malformed, Postgres or the
    /// migrations fail, a fixture row cannot be written or removed, or a tenant
    /// sees another's user or misses its own.
    #[tokio::test]
    async fn cross_tenant_rls_filters_row_by_tenant() {
        let migrator_url = database_url();
        let app_url = app_database_url();

        let store = owner_pool(&migrator_url).await.expect("migrator connects");
        migrate_under_lease(store.pool())
            .await
            .expect("migrations apply");

        let app_pool = build_app_pool(&app_url).await.expect("app pool connects");

        let tenant_a = DataTenantId::new_v7();
        let tenant_b = DataTenantId::new_v7();
        let suffix = tenant_a.as_uuid().to_string();
        let user_id = Uuid::now_v7();

        insert_tenant(store.pool(), tenant_a, &format!("rls-a-{suffix}")).await;
        insert_tenant(store.pool(), tenant_b, &format!("rls-b-{suffix}")).await;
        insert_auth_user(store.pool(), tenant_a, user_id, "rls").await;

        {
            let mut conn = TenantConn::acquire(&app_pool, tenant_b)
                .await
                .expect("tenant_b conn acquired");
            let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM wyrd.auth_users")
                .fetch_one(&mut **conn.transaction())
                .await
                .expect("count query succeeds");
            assert_eq!(
                count.0, 0,
                "tenant_b must see zero rows seeded for tenant_a"
            );
        }

        {
            let mut conn = TenantConn::acquire(&app_pool, tenant_a)
                .await
                .expect("tenant_a conn acquired");
            let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM wyrd.auth_users")
                .fetch_one(&mut **conn.transaction())
                .await
                .expect("count query succeeds");
            assert_eq!(count.0, 1, "tenant_a must see their own seeded row");
        }

        cleanup_refresh_token_test_rows(store.pool(), tenant_a, tenant_b)
            .await
            .expect("RLS test rows clean up");
    }

    /// The tenant-bound storage upload queries round-trip one Card upload
    /// under its tenant's connection: insert, pending dedupe lookup, and the
    /// lifecycle transitions read back what was written.
    ///
    /// # Panics
    /// Panics when Postgres setup, a query, or a commit fails, or a read-back
    /// row differs from what was written.
    #[tokio::test]
    async fn storage_queries_round_trip_under_tenant_conn() {
        let migrator_url = database_url();
        let app_url = app_database_url();

        let store = owner_pool(&migrator_url).await.expect("migrator connects");
        migrate_under_lease(store.pool())
            .await
            .expect("migrations apply");

        let app_pool = build_app_pool(&app_url).await.expect("app pool connects");
        let tenant = DataTenantId::new_v7();
        let slug = format!("storage-{}", tenant.as_uuid());
        insert_tenant(store.pool(), tenant, &slug).await;

        let upload_id = Uuid::now_v7();
        let card_uid = DataTenantId::new_v7().as_uuid().to_string();
        let sha = "A".repeat(43) + "=";
        let storage_path = format!("{tenant}/cards/{card_uid}/model.bin");

        {
            let mut conn = TenantConn::acquire(&app_pool, tenant)
                .await
                .expect("tenant conn acquired");

            storage::multipart_uploads::insert_initiating(
                &mut conn,
                storage::multipart_uploads::NewMultipartUpload {
                    id: upload_id,
                    card_uid: Some(&card_uid),
                    relative_path: "model.bin",
                    storage_path: &storage_path,
                    backend: StorageBackendKind::S3,
                    wire_protocol: WireProtocol::MultipartV1,
                    expected_sha256: &sha,
                    expected_size_bytes: 5_242_880,
                    content_type: Some("application/octet-stream"),
                    part_count_planned: 1,
                    part_size_bytes: 5_242_880,
                    block_count_planned: None,
                    ttl_secs: 3600,
                },
            )
            .await
            .expect("initiating upload inserts");

            storage::multipart_uploads::mark_pending(
                &mut conn,
                upload_id,
                Some("backend-upload-id"),
            )
            .await
            .expect("upload marks pending");

            let pending = storage::multipart_uploads::find_pending_for_dedupe(
                &mut conn,
                Some(&card_uid),
                "model.bin",
                &sha,
            )
            .await
            .expect("pending lookup succeeds")
            .expect("pending row found");
            assert_eq!(pending.backend, StorageBackendKind::S3);
            assert_eq!(pending.wire_protocol, WireProtocol::MultipartV1);

            // Card activation may verify the object and complete the row
            // before the storage completion route persists its own result.
            storage::multipart_uploads::mark_completed_if_pending(&mut conn, upload_id)
                .await
                .expect("card activation completes the upload first");
            storage::multipart_uploads::mark_completed(&mut conn, upload_id)
                .await
                .expect("storage completion accepts the already completed upload");

            storage::idempotency::store(
                &mut conn,
                "idem-key",
                &[7_u8; 32],
                200,
                &storage::idempotency::UploadInitReplaySeed {
                    upload_id: UploadId::new().to_string(),
                    storage_path: storage_path.clone(),
                    backend: StorageBackendKind::S3,
                    wire_protocol: WireProtocol::MultipartV1,
                },
                Duration::from_mins(1),
            )
            .await
            .expect("idempotency seed stores");

            let cached = storage::idempotency::get(&mut conn, "idem-key", &[7_u8; 32])
                .await
                .expect("idempotency seed fetch succeeds")
                .expect("idempotency seed exists");
            assert_eq!(cached.status, 200);
            assert_eq!(cached.seed.storage_path, storage_path);

            let conflict = storage::idempotency::get(&mut conn, "idem-key", &[8_u8; 32]).await;
            assert!(
                matches!(conflict, Err(wyrd_sql::SqlError::Conflict { .. })),
                "idempotency key reused with different body must return SqlError::Conflict, got {conflict:?}"
            );

            conn.commit().await.expect("storage transaction commits");
        }

        cleanup_storage_test_rows(store.pool(), &[tenant])
            .await
            .expect("storage test rows clean up");
    }

    /// A fresh installation keeps upload sessions and Card manifests in
    /// Postgres but no completed-object inventory: that lives only in
    /// `bifrost.storage.objects`.
    ///
    /// # Panics
    /// Panics when the database DSNs are absent or invalid, migrations fail,
    /// the removed inventory table exists, or a coordination table is
    /// missing.
    #[tokio::test]
    async fn fresh_install_has_no_postgres_object_inventory() {
        let url = database_url();
        let store = owner_pool(&url).await.expect("migrator connects");
        migrate_under_lease(store.pool())
            .await
            .expect("migrations apply");
        for (table, present) in [
            ("wyrd.storage_artifact_metadata", false),
            ("wyrd.storage_multipart_uploads", true),
            ("wyrd.card_artifact_manifest", true),
        ] {
            let found: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
                .bind(table)
                .fetch_one(store.pool())
                .await
                .expect("catalog lookup succeeds");
            assert_eq!(found.is_some(), present, "{table} presence");
        }
    }

    /// The operator sweep query selects an expired pending upload with its
    /// persisted owning Card, and the tenant-bound abort retires it.
    ///
    /// # Panics
    /// Panics when Postgres setup, a query, or a commit fails, or the expired
    /// upload is not selected with its owner or is still completable.
    #[tokio::test]
    async fn storage_admin_queries_find_and_abort_expired_uploads() {
        let url = database_url();

        let store = owner_pool(&url).await.expect("connects to postgres");
        migrate_under_lease(store.pool())
            .await
            .expect("migrations apply");

        let tenant = DataTenantId::new_v7();
        let slug = format!("stor-admin-{}", tenant.as_uuid());
        insert_tenant(store.pool(), tenant, &slug).await;

        let upload_id = Uuid::now_v7();
        let card_uid = DataTenantId::new_v7().as_uuid().to_string();
        let sha = "C".repeat(43) + "=";
        let storage_path = format!("{tenant}/cards/{card_uid}/expired.bin");

        sqlx::query(
            "INSERT INTO wyrd.storage_multipart_uploads
             (id, data_tenant_id, card_uid, relative_path, storage_path,
              backend, wire_protocol, expected_sha256, expected_size_bytes,
              part_count_planned, part_size_bytes, status, expires_at)
         VALUES
             ($1, $2, $3, 'expired.bin', $4,
              's3', 'multipart_v1', $5, 1,
              1, 1, 'pending', now() - interval '1 hour')",
        )
        .bind(upload_id)
        .bind(tenant.as_uuid())
        .bind(&card_uid)
        .bind(&storage_path)
        .bind(&sha)
        .execute(store.pool())
        .await
        .expect("expired upload row inserts");

        let rows = storage::admin::multipart_uploads::expired_uploads_batch(
            &wyrd_sql::OperatorPool::from(store.pool().clone()),
            10,
            std::time::Duration::from_secs(30),
        )
        .await
        .expect("expired upload query succeeds");
        assert_eq!(
            rows.iter()
                .find(|row| row.id == upload_id)
                .map(|row| row.card_uid.as_deref()),
            Some(Some(card_uid.as_str())),
            "expired upload must be selected for sweeping with its owner"
        );

        let mut conn = TenantConn::acquire(store.pool(), tenant)
            .await
            .expect("tenant connection opens");
        storage::multipart_uploads::mark_aborted_if_open(&mut conn, upload_id, "test-sweeper")
            .await
            .expect("admin abort update succeeds");
        storage::multipart_uploads::mark_completed(&mut conn, upload_id)
            .await
            .expect_err("an aborted upload cannot be completed");
        conn.commit().await.expect("admin abort commits");

        cleanup_storage_test_rows(store.pool(), &[tenant])
            .await
            .expect("storage admin test rows clean up");
    }

    // ---------------------------------------------------------------------------
    // Cloud-issuer behavioral contract tests
    // ---------------------------------------------------------------------------

    /// Migrations leave tenant-scoped unique indexes on trusted issuers and on
    /// workload bindings, the keys that identity lookups rely on being
    /// unambiguous.
    ///
    /// # Panics
    /// Panics when a database DSN is missing or malformed, Postgres or the
    /// migrations fail, or either unique index is absent.
    #[tokio::test]
    async fn cloud_issuer_unique_constraints_exist() {
        let url = database_url();

        let store = owner_pool(&url).await.expect("connects to postgres");
        migrate_under_lease(store.pool())
            .await
            .expect("migrations apply");

        let pool = store.pool();

        let trusted_issuers_unique: (bool,) = sqlx::query_as(
            "SELECT EXISTS (
            SELECT 1 FROM pg_indexes
            WHERE schemaname = 'wyrd'
              AND tablename  = 'auth_trusted_issuers'
              AND indexdef LIKE '%UNIQUE%'
              AND indexdef LIKE '%data_tenant_id%'
              AND indexdef LIKE '%issuer_url%'
        )",
        )
        .fetch_one(pool)
        .await
        .expect("index query succeeds");

        assert!(
            trusted_issuers_unique.0,
            "auth_trusted_issuers must have a unique index on (data_tenant_id, issuer_url)"
        );

        let workload_bindings_unique: (bool,) = sqlx::query_as(
            "SELECT EXISTS (
            SELECT 1 FROM pg_indexes
            WHERE schemaname = 'wyrd'
              AND tablename  = 'auth_workload_bindings'
              AND indexdef LIKE '%UNIQUE%'
              AND indexdef LIKE '%data_tenant_id%'
              AND indexdef LIKE '%issuer_url%'
              AND indexdef LIKE '%subject%'
        )",
        )
        .fetch_one(pool)
        .await
        .expect("index query succeeds");

        assert!(
            workload_bindings_unique.0,
            "auth_workload_bindings must have a unique index on (data_tenant_id, issuer_url, subject)"
        );
    }

    /// The trusted-issuer foreign key refuses to delete an issuer while a
    /// workload binding still references it.
    ///
    /// # Panics
    /// Panics when Postgres or the migrations are unavailable, a fixture
    /// insert or cleanup fails, or deleting the referenced issuer does not
    /// fail with a database error.
    #[tokio::test]
    async fn cloud_issuer_fk_rejects_delete_with_live_binding() {
        let url = database_url();

        let store = owner_pool(&url).await.expect("connects to postgres");
        migrate_under_lease(store.pool())
            .await
            .expect("migrations apply");

        let pool = store.pool();
        let tenant = DataTenantId::new_v7();
        let suffix = tenant.as_uuid().to_string();
        let issuer_url = format!("https://idp.example.com/fk-test-{suffix}");

        insert_tenant(pool, tenant, &format!("fk-test-{suffix}")).await;
        insert_trusted_issuer(pool, tenant, &issuer_url).await;
        insert_workload_binding(
            pool,
            tenant,
            &issuer_url,
            "system:serviceaccount:default:wyrd",
        )
        .await;

        // Attempt to delete the referenced issuer — must be rejected by the FK.
        let result = sqlx::query(
            "DELETE FROM wyrd.auth_trusted_issuers
          WHERE data_tenant_id = $1 AND issuer_url = $2",
        )
        .bind(tenant.as_uuid())
        .bind(&issuer_url)
        .execute(pool)
        .await;

        assert!(
            matches!(result, Err(sqlx::Error::Database(_))),
            "deleting an issuer with live workload bindings must fail with an FK violation: {result:?}"
        );

        // Cleanup: bindings first, then issuers, then tenants.
        sqlx::query("DELETE FROM wyrd.auth_workload_bindings WHERE data_tenant_id = $1")
            .bind(tenant.as_uuid())
            .execute(pool)
            .await
            .expect("binding cleanup succeeds");
        sqlx::query("DELETE FROM wyrd.auth_trusted_issuers WHERE data_tenant_id = $1")
            .bind(tenant.as_uuid())
            .execute(pool)
            .await
            .expect("issuer cleanup succeeds");
        sqlx::query("DELETE FROM wyrd.auth_service_accounts WHERE data_tenant_id = $1")
            .bind(tenant.as_uuid())
            .execute(pool)
            .await
            .expect("account cleanup succeeds");
        sqlx::query("DELETE FROM platform.tenants WHERE data_tenant_id = $1")
            .bind(tenant.as_uuid())
            .execute(pool)
            .await
            .expect("tenant cleanup succeeds");
    }

    /// A workload binding maps a subject to a stable Service account with no
    /// workload root, and deleting that account removes its bindings.
    ///
    /// # Panics
    /// Panics when Postgres or the migrations are unavailable, a fixture
    /// insert, read, or cleanup fails, the stored binding carries another
    /// account or a workload UID, or a binding survives its account's deletion.
    #[tokio::test]
    async fn cloud_issuer_binding_maps_a_stable_account() {
        let url = database_url();

        let store = owner_pool(&url).await.expect("connects to postgres");
        migrate_under_lease(store.pool())
            .await
            .expect("migrations apply");

        let pool = store.pool();
        let tenant = DataTenantId::new_v7();
        let suffix = tenant.as_uuid().to_string();
        let issuer_url = format!("https://idp.example.com/account-test-{suffix}");
        let subject = format!("system:sa:{suffix}");

        insert_tenant(pool, tenant, &format!("account-{suffix}")).await;
        insert_trusted_issuer(pool, tenant, &issuer_url).await;
        let account = insert_workload_binding(pool, tenant, &issuer_url, &subject).await;

        let row: (Uuid, Option<Uuid>) = sqlx::query_as(
            "SELECT principal_id, workload_uid FROM wyrd.auth_workload_bindings
          WHERE data_tenant_id = $1 AND issuer_url = $2 AND subject = $3",
        )
        .bind(tenant.as_uuid())
        .bind(&issuer_url)
        .bind(&subject)
        .fetch_one(pool)
        .await
        .expect("binding select succeeds");
        assert_eq!(row, (account, None), "a binding maps an account, no root");

        sqlx::query("DELETE FROM wyrd.auth_service_accounts WHERE id = $1")
            .bind(account)
            .execute(pool)
            .await
            .expect("account deletes");
        let remaining: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM wyrd.auth_workload_bindings WHERE data_tenant_id = $1",
        )
        .bind(tenant.as_uuid())
        .fetch_one(pool)
        .await
        .expect("bindings count");
        assert_eq!(remaining, 0, "deleting the account removes its bindings");

        // Cleanup.
        sqlx::query("DELETE FROM wyrd.auth_workload_bindings WHERE data_tenant_id = $1")
            .bind(tenant.as_uuid())
            .execute(pool)
            .await
            .expect("binding cleanup succeeds");
        sqlx::query("DELETE FROM wyrd.auth_trusted_issuers WHERE data_tenant_id = $1")
            .bind(tenant.as_uuid())
            .execute(pool)
            .await
            .expect("issuer cleanup succeeds");
        sqlx::query("DELETE FROM platform.tenants WHERE data_tenant_id = $1")
            .bind(tenant.as_uuid())
            .execute(pool)
            .await
            .expect("tenant cleanup succeeds");
    }

    /// Trusted issuers are private to a tenant: row-level security hides
    /// another tenant's issuer, two tenants may trust the same URL, and one
    /// tenant cannot register it twice.
    ///
    /// # Panics
    /// Panics when a database DSN is missing or malformed, Postgres or the
    /// migrations fail, a fixture row cannot be written or removed, a tenant
    /// sees the wrong issuers, the shared URL is refused, or the same-tenant
    /// duplicate is accepted.
    #[tokio::test]
    async fn cloud_issuer_cross_tenant_rls_and_unique_constraints() {
        let migrator_url = database_url();
        let app_url = app_database_url();

        let store = owner_pool(&migrator_url).await.expect("migrator connects");
        migrate_under_lease(store.pool())
            .await
            .expect("migrations apply");

        let app_pool = build_app_pool(&app_url).await.expect("app pool connects");

        let tenant_a = DataTenantId::new_v7();
        let tenant_b = DataTenantId::new_v7();
        let suffix = tenant_a.as_uuid().to_string();
        let issuer_url = format!("https://shared-idp.example.com/{suffix}");

        insert_tenant(store.pool(), tenant_a, &format!("ci-a-{suffix}")).await;
        insert_tenant(store.pool(), tenant_b, &format!("ci-b-{suffix}")).await;

        // Insert issuer for tenant A via migrator pool (bypasses RLS).
        insert_trusted_issuer(store.pool(), tenant_a, &issuer_url).await;

        // Tenant B must see zero rows — RLS filters out tenant A's issuers.
        {
            let mut conn = TenantConn::acquire(&app_pool, tenant_b)
                .await
                .expect("tenant_b conn acquired");
            let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM wyrd.auth_trusted_issuers")
                .fetch_one(&mut **conn.transaction())
                .await
                .expect("count query succeeds");
            assert_eq!(
                count.0, 0,
                "tenant_b must see zero trusted issuers seeded for tenant_a"
            );
        }

        // Tenant A must see its own issuer.
        {
            let mut conn = TenantConn::acquire(&app_pool, tenant_a)
                .await
                .expect("tenant_a conn acquired");
            let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM wyrd.auth_trusted_issuers")
                .fetch_one(&mut **conn.transaction())
                .await
                .expect("count query succeeds");
            assert_eq!(count.0, 1, "tenant_a must see its own trusted issuer");
        }

        // Same issuer_url is insertable under tenant B (cross-tenant isolation).
        insert_trusted_issuer(store.pool(), tenant_b, &issuer_url).await;

        // Duplicate (data_tenant_id, issuer_url) within tenant A must be rejected.
        let duplicate = insert_trusted_issuer_result(store.pool(), tenant_a, &issuer_url).await;
        assert!(
            duplicate.is_err(),
            "duplicate (data_tenant_id, issuer_url) within the same tenant must be rejected"
        );

        // Cleanup.
        sqlx::query("DELETE FROM wyrd.auth_trusted_issuers WHERE data_tenant_id IN ($1, $2)")
            .bind(tenant_a.as_uuid())
            .bind(tenant_b.as_uuid())
            .execute(store.pool())
            .await
            .expect("issuer cleanup succeeds");
        sqlx::query("DELETE FROM platform.tenants WHERE data_tenant_id IN ($1, $2)")
            .bind(tenant_a.as_uuid())
            .bind(tenant_b.as_uuid())
            .execute(store.pool())
            .await
            .expect("tenant cleanup succeeds");
    }

    /// The tenant read path returns every trusted-issuer column and the
    /// NULL-audience workload binding verbatim, and RLS hides both from
    /// another tenant that registers the same issuer URL.
    ///
    /// # Panics
    /// Panics when Postgres, the app role, or the migrations are unavailable, a
    /// fixture insert, read, or cleanup fails, a column or the sealed secret
    /// differs from what was written, or one tenant sees the other's issuer or
    /// binding.
    #[tokio::test]
    async fn cloud_issuer_read_path_roundtrips_and_rls() {
        let migrator_url = database_url();
        let app_url = app_database_url();

        let store = owner_pool(&migrator_url).await.expect("migrator connects");
        migrate_under_lease(store.pool())
            .await
            .expect("migrations apply");

        let app_pool = build_app_pool(&app_url).await.expect("app pool connects");

        let tenant_a = DataTenantId::new_v7();
        let tenant_b = DataTenantId::new_v7();
        let suffix = tenant_a.as_uuid().to_string();
        let issuer_url = format!("https://human-idp.example.com/{suffix}");
        let subject = format!("user-sub-{suffix}");

        // 12-byte nonce + 16-byte ciphertext (representative AES-GCM bytes).
        let secret_bytes: Vec<u8> = (0u8..28).collect();

        insert_tenant(store.pool(), tenant_a, &format!("rp-a-{suffix}")).await;
        insert_tenant(store.pool(), tenant_b, &format!("rp-b-{suffix}")).await;

        // Insert a secret-bearing Workload issuer with a populated
        // group_role_map and client_secret_enc; human trust lives in
        // auth_human_connections.
        insert_secret_issuer(store.pool(), tenant_a, &issuer_url, &secret_bytes).await;
        let account = insert_workload_binding(store.pool(), tenant_a, &issuer_url, &subject).await;

        // Read back under TenantConn(A) and assert every column round-trips.
        {
            let mut conn = TenantConn::acquire(&app_pool, tenant_a)
                .await
                .expect("tenant_a conn acquired");

            let issuers = trusted_issuers_for_tenant(&mut conn)
                .await
                .expect("issuer query succeeds");
            assert_eq!(issuers.len(), 1, "tenant_a must see exactly its own issuer");

            let row = &issuers[0];
            assert_eq!(row.issuer_url, issuer_url);
            assert_eq!(row.jwks_uri, format!("{issuer_url}/.well-known/jwks.json"));
            assert_eq!(row.expected_audience, "audience-test");
            assert_eq!(row.client_id, "client-id-test");
            assert_eq!(row.client_auth, "SecretBasic");
            assert_eq!(row.principal_kind, "Workload");
            assert_eq!(row.jwks_ttl_secs, 300);
            assert_eq!(
                row.client_secret_enc.as_deref(),
                Some(secret_bytes.as_slice()),
                "client_secret_enc bytes must be identical — no decode or trim"
            );

            // group_role_map must survive round-trip.
            let group_map = row
                .group_role_map
                .as_object()
                .expect("group_role_map is a JSON object");
            assert!(
                group_map.contains_key("admins"),
                "group_role_map must retain 'admins' key"
            );
            let admins = group_map["admins"].as_array().expect("admins is array");
            assert_eq!(admins.len(), 1);
            assert_eq!(admins[0], "admin-role");

            // default_roles round-trip.
            let default_roles = row
                .default_roles
                .as_array()
                .expect("default_roles is a JSON array");
            assert_eq!(default_roles.len(), 1);
            assert_eq!(default_roles[0], "default-role");

            // Binding lookup — NULL audience falls back to the NULL-audience row.
            let binding = workload_binding_by_subject(&mut conn, &issuer_url, &subject, None)
                .await
                .expect("binding query succeeds")
                .expect("binding must exist for tenant_a");
            assert_eq!(binding.issuer_url, issuer_url);
            assert_eq!(binding.subject, subject);
            assert!(binding.audience.is_none());
            assert_eq!(binding.principal_id, account);
            assert_eq!(binding.workload_uid, None);
        }

        // Seed the same issuer_url under tenant B.
        insert_trusted_issuer(store.pool(), tenant_b, &issuer_url).await;

        // Tenant A's read must still see exactly 1 issuer (its own) — not B's.
        {
            let mut conn = TenantConn::acquire(&app_pool, tenant_a)
                .await
                .expect("tenant_a conn acquired");
            let issuers = trusted_issuers_for_tenant(&mut conn)
                .await
                .expect("issuer query succeeds");
            assert_eq!(
                issuers.len(),
                1,
                "tenant_a must still see exactly 1 issuer after tenant_b's row is added"
            );
        }

        // Tenant B's binding lookup for tenant A's subject must return None (RLS).
        {
            let mut conn = TenantConn::acquire(&app_pool, tenant_b)
                .await
                .expect("tenant_b conn acquired");
            let binding = workload_binding_by_subject(&mut conn, &issuer_url, &subject, None)
                .await
                .expect("binding query succeeds");
            assert!(
                binding.is_none(),
                "tenant_b must not see tenant_a's workload binding"
            );
        }

        // Cleanup: bindings first (FK), then issuers, then tenants.
        sqlx::query("DELETE FROM wyrd.auth_workload_bindings WHERE data_tenant_id IN ($1, $2)")
            .bind(tenant_a.as_uuid())
            .bind(tenant_b.as_uuid())
            .execute(store.pool())
            .await
            .expect("binding cleanup succeeds");
        sqlx::query("DELETE FROM wyrd.auth_trusted_issuers WHERE data_tenant_id IN ($1, $2)")
            .bind(tenant_a.as_uuid())
            .bind(tenant_b.as_uuid())
            .execute(store.pool())
            .await
            .expect("issuer cleanup succeeds");
        sqlx::query("DELETE FROM wyrd.auth_service_accounts WHERE data_tenant_id = $1")
            .bind(tenant_a.as_uuid())
            .execute(store.pool())
            .await
            .expect("account cleanup succeeds");
        sqlx::query("DELETE FROM platform.tenants WHERE data_tenant_id IN ($1, $2)")
            .bind(tenant_a.as_uuid())
            .bind(tenant_b.as_uuid())
            .execute(store.pool())
            .await
            .expect("tenant cleanup succeeds");
    }

    /// The tenant write path inserts issuers and bindings, refuses duplicates
    /// with a unique violation, blocks an issuer delete behind a live binding,
    /// and removes the bindings and then the issuer on cascade.
    ///
    /// # Panics
    /// Panics when Postgres, the app role, or the migrations are unavailable, a
    /// write, read, commit, or cleanup step fails, a duplicate does not raise
    /// `UniqueViolation`, the blocked delete does not raise `FkViolation`, a
    /// delete reports another row count, or a row survives the cascade.
    #[tokio::test]
    async fn cloud_issuer_crud_write_path_conflict_and_cascade() {
        let migrator_url = database_url();
        let app_url = app_database_url();

        let store = owner_pool(&migrator_url).await.expect("migrator connects");
        migrate_under_lease(store.pool())
            .await
            .expect("migrations apply");
        let app_pool = build_app_pool(&app_url).await.expect("app pool connects");

        let tenant = DataTenantId::new_v7();
        let suffix = tenant.as_uuid().to_string();
        let issuer_url = format!("https://crud-idp.example.com/{suffix}");
        let subject = format!("svc-sub-{suffix}");
        // Representative AES-GCM bytes (12-byte nonce + 16-byte ciphertext).
        let secret_bytes: Vec<u8> = (40u8..68).collect();

        insert_tenant(store.pool(), tenant, &format!("crud-{suffix}")).await;

        let issuer_write = TrustedIssuerWrite {
            issuer_url: issuer_url.clone(),
            jwks_uri: format!("{issuer_url}/jwks"),
            expected_audience: "wyrd-api".to_owned(),
            client_id: "wyrd-client".to_owned(),
            client_auth: "SecretBasic".to_owned(),
            claim_mapping: serde_json::json!({ "subject": "sub" }),
            group_role_map: serde_json::json!({}),
            default_roles: serde_json::json!([]),
            principal_kind: "Workload".to_owned(),
            jwks_ttl_secs: 3600,
            client_secret_enc: Some(secret_bytes.clone()),
        };
        let binding_write = WorkloadBindingWrite {
            issuer_url: issuer_url.clone(),
            subject: subject.clone(),
            audience: None,
            principal_id: insert_service_account(store.pool(), tenant).await,
            workload_uid: None,
        };

        // Insert persists, and the encrypted-secret bytes round-trip verbatim.
        {
            let mut conn = TenantConn::acquire(&app_pool, tenant)
                .await
                .expect("conn acquired");
            insert_trusted_issuer_query(&mut conn, &issuer_write)
                .await
                .expect("issuer inserts");
            conn.commit().await.expect("insert commits");

            let mut conn = TenantConn::acquire(&app_pool, tenant)
                .await
                .expect("conn acquired");
            let row = trusted_issuer_by_url(&mut conn, &issuer_url)
                .await
                .expect("get query succeeds")
                .expect("issuer exists");
            assert_eq!(
                row.client_secret_enc.as_deref(),
                Some(secret_bytes.as_slice())
            );
            assert_eq!(row.client_auth, "SecretBasic");
        }

        // A duplicate insert raises a unique violation, not a silent upsert.
        {
            let mut conn = TenantConn::acquire(&app_pool, tenant)
                .await
                .expect("conn acquired");
            let error = insert_trusted_issuer_query(&mut conn, &issuer_write)
                .await
                .expect_err("duplicate issuer must conflict");
            assert!(matches!(
                SqlError::from(error),
                SqlError::UniqueViolation { .. }
            ));
        }

        // Insert a binding; a duplicate binding also conflicts.
        {
            let mut conn = TenantConn::acquire(&app_pool, tenant)
                .await
                .expect("conn acquired");
            insert_workload_binding_query(&mut conn, &binding_write)
                .await
                .expect("binding inserts");
            conn.commit().await.expect("binding commits");

            let mut conn = TenantConn::acquire(&app_pool, tenant)
                .await
                .expect("conn acquired");
            let error = insert_workload_binding_query(&mut conn, &binding_write)
                .await
                .expect_err("duplicate binding must conflict");
            assert!(matches!(
                SqlError::from(error),
                SqlError::UniqueViolation { .. }
            ));
        }

        // Deleting the issuer while a binding references it fails closed (FK restrict).
        {
            let mut conn = TenantConn::acquire(&app_pool, tenant)
                .await
                .expect("conn acquired");
            let error = delete_trusted_issuer(&mut conn, &issuer_url)
                .await
                .expect_err("issuer delete blocked by live binding");
            assert!(matches!(
                SqlError::from(error),
                SqlError::FkViolation { .. }
            ));
        }

        // Deleting a non-existent binding removes zero rows.
        {
            let mut conn = TenantConn::acquire(&app_pool, tenant)
                .await
                .expect("conn acquired");
            let removed = delete_workload_binding(&mut conn, &issuer_url, "no-such-subject")
                .await
                .expect("delete query succeeds");
            assert_eq!(removed, 0);
            conn.commit().await.expect("commit");
        }

        // Cascade: remove the bindings, then the issuer; both are gone.
        {
            let mut conn = TenantConn::acquire(&app_pool, tenant)
                .await
                .expect("conn acquired");
            let bindings_removed = delete_workload_bindings_for_issuer(&mut conn, &issuer_url)
                .await
                .expect("cascade binding delete succeeds");
            assert_eq!(bindings_removed, 1);
            let issuer_removed = delete_trusted_issuer(&mut conn, &issuer_url)
                .await
                .expect("issuer delete succeeds");
            assert_eq!(issuer_removed, 1);
            conn.commit().await.expect("cascade commits");

            let mut conn = TenantConn::acquire(&app_pool, tenant)
                .await
                .expect("conn acquired");
            assert!(
                trusted_issuer_by_url(&mut conn, &issuer_url)
                    .await
                    .expect("get succeeds")
                    .is_none()
            );
            assert!(
                workload_binding_by_key(&mut conn, &issuer_url, &subject)
                    .await
                    .expect("get succeeds")
                    .is_none()
            );
        }

        sqlx::query("DELETE FROM wyrd.auth_service_accounts WHERE data_tenant_id = $1")
            .bind(tenant.as_uuid())
            .execute(store.pool())
            .await
            .expect("account cleanup succeeds");
        sqlx::query("DELETE FROM platform.tenants WHERE data_tenant_id = $1")
            .bind(tenant.as_uuid())
            .execute(store.pool())
            .await
            .expect("tenant cleanup succeeds");
    }

    /// Insert a secret-bearing `SecretBasic` Workload issuer through the
    /// migrator pool, so read-path tests can assert byte-exact ciphertext.
    ///
    /// # Panics
    /// Panics when the insert fails.
    async fn insert_secret_issuer(
        pool: &PgPool,
        data_tenant_id: DataTenantId,
        issuer_url: &str,
        client_secret_enc: &[u8],
    ) {
        sqlx::query(
            "INSERT INTO wyrd.auth_trusted_issuers
             (data_tenant_id, issuer_url, jwks_uri, expected_audience, client_id,
              client_auth, claim_mapping, group_role_map, default_roles,
              principal_kind, jwks_ttl_secs, client_secret_enc)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(data_tenant_id.as_uuid())
        .bind(issuer_url)
        .bind(format!("{issuer_url}/.well-known/jwks.json"))
        .bind("audience-test")
        .bind("client-id-test")
        .bind("SecretBasic")
        .bind(serde_json::json!({"subject": "sub", "email": "email", "groups": "groups"}))
        .bind(serde_json::json!({"admins": ["admin-role"], "viewers": ["viewer-role"]}))
        .bind(serde_json::json!(["default-role"]))
        .bind("Workload")
        .bind(300_i64)
        .bind(client_secret_enc)
        .execute(pool)
        .await
        .expect("secret-bearing issuer inserts");
    }

    async fn insert_trusted_issuer(pool: &PgPool, data_tenant_id: DataTenantId, issuer_url: &str) {
        insert_trusted_issuer_result(pool, data_tenant_id, issuer_url)
            .await
            .expect("trusted issuer inserts");
    }

    async fn insert_trusted_issuer_result(
        pool: &PgPool,
        data_tenant_id: DataTenantId,
        issuer_url: &str,
    ) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
        sqlx::query(
            "INSERT INTO wyrd.auth_trusted_issuers
             (data_tenant_id, issuer_url, jwks_uri, expected_audience, client_id,
              client_auth, claim_mapping, group_role_map, default_roles,
              principal_kind, jwks_ttl_secs)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(data_tenant_id.as_uuid())
        .bind(issuer_url)
        .bind(format!("{issuer_url}/.well-known/jwks.json"))
        .bind("wyrd-test-audience")
        .bind("wyrd-test-client")
        .bind("PrivateKeyJwt")
        .bind(serde_json::json!({"subject": "sub"}))
        .bind(serde_json::json!({}))
        .bind(serde_json::json!([]))
        .bind("Workload")
        .bind(3600_i64)
        .execute(pool)
        .await
    }

    /// Insert one workload binding of `subject` to a fresh Service account;
    /// return the account id.
    ///
    /// # Panics
    /// Panics when either insert fails.
    async fn insert_workload_binding(
        pool: &PgPool,
        data_tenant_id: DataTenantId,
        issuer_url: &str,
        subject: &str,
    ) -> Uuid {
        let account = insert_service_account(pool, data_tenant_id).await;
        sqlx::query(
            "INSERT INTO wyrd.auth_workload_bindings
             (data_tenant_id, issuer_url, subject, principal_id)
         VALUES ($1, $2, $3, $4)",
        )
        .bind(data_tenant_id.as_uuid())
        .bind(issuer_url)
        .bind(subject)
        .bind(account)
        .execute(pool)
        .await
        .expect("workload binding inserts");
        account
    }

    /// Insert one unrestricted Service account; return its id.
    ///
    /// # Panics
    /// Panics when the insert fails.
    async fn insert_service_account(pool: &PgPool, data_tenant_id: DataTenantId) -> Uuid {
        let account = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO wyrd.auth_service_accounts
             (id, data_tenant_id, principal_kind, name, status, sub_principal_id, act_principal_id)
         VALUES ($1, $2, 'service', $3, 'active', $1, $1)",
        )
        .bind(account)
        .bind(data_tenant_id.as_uuid())
        .bind(format!("runtime-{account}"))
        .execute(pool)
        .await
        .expect("account inserts");
        account
    }

    /// Insert one workload binding as the pre-stable-account schema stored it.
    ///
    /// # Panics
    /// Panics when the insert fails.
    async fn insert_legacy_workload_binding(
        pool: &PgPool,
        data_tenant_id: DataTenantId,
        issuer_url: &str,
        subject: &str,
    ) {
        sqlx::query(
            "INSERT INTO wyrd.auth_workload_bindings
             (data_tenant_id, issuer_url, subject, card_ref)
         VALUES ($1, $2, $3, $4)",
        )
        .bind(data_tenant_id.as_uuid())
        .bind(issuer_url)
        .bind(subject)
        .bind(serde_json::json!({ "kind": "Service", "name": "svc", "version": "1.0.0" }))
        .execute(pool)
        .await
        .expect("legacy workload binding inserts");
    }

    async fn assert_regclass_exists(pool: &PgPool, name: &str, expected: bool) {
        let row: (bool,) = sqlx::query_as("SELECT to_regclass($1) IS NOT NULL")
            .bind(name)
            .fetch_one(pool)
            .await
            .expect("to_regclass query succeeds");

        assert_eq!(row.0, expected, "unexpected existence for {name}");
    }

    async fn assert_current_tenant_parallel_restricted(pool: &PgPool) {
        let row: (bool,) = sqlx::query_as(
            "SELECT p.proparallel = 'r'
         FROM pg_proc p
         JOIN pg_namespace n ON n.oid = p.pronamespace
         WHERE n.nspname = 'wyrd'
           AND p.proname = 'current_tenant'",
        )
        .fetch_one(pool)
        .await
        .expect("current_tenant function metadata query succeeds");

        assert!(
            row.0,
            "wyrd.current_tenant() must be PARALLEL RESTRICTED — it reads a transaction-local GUC \
         that parallel workers do not inherit"
        );
    }

    async fn assert_platform_resolver_shape(pool: &PgPool) {
        let row: (bool, bool, bool) = sqlx::query_as(
            "SELECT
             p.prosecdef,
             p.provolatile = 'v',
             COALESCE(p.proconfig, ARRAY[]::text[]) @> ARRAY['search_path=pg_catalog, platform']
         FROM pg_proc p
         JOIN pg_namespace n ON n.oid = p.pronamespace
         WHERE n.nspname = 'platform'
           AND p.proname = 'resolve_tenant_by_slug'
           AND pg_get_function_arguments(p.oid) = 'p_slug text'",
        )
        .fetch_one(pool)
        .await
        .expect("platform resolver metadata query succeeds");

        assert!(
            row.0,
            "platform.resolve_tenant_by_slug must be SECURITY DEFINER"
        );
        assert!(
            row.1,
            "platform.resolve_tenant_by_slug must be VOLATILE: it raises the operator flag"
        );
        assert!(
            row.2,
            "platform.resolve_tenant_by_slug must pin search_path to pg_catalog, platform"
        );
    }

    /// Asserts that the `wyrd` tables whose names match the SQL `like` pattern
    /// are exactly `expected_tables`, each enabling and forcing row-level
    /// security under the canonical `tenant_isolation` policy.
    ///
    /// # Panics
    ///
    /// Panics when the catalog query fails, the matching tables differ, or a
    /// table lacks forced RLS or the policy.
    async fn assert_rls_metadata(pool: &PgPool, like: &str, expected_tables: &[&str]) {
        let rows: Vec<(String, bool, bool, bool)> = sqlx::query_as(
            "SELECT
             c.relname,
             c.relrowsecurity,
             c.relforcerowsecurity,
             EXISTS (
                 SELECT 1
                 FROM pg_policies p
                 WHERE p.schemaname = 'wyrd'
                   AND p.tablename = c.relname
                   AND p.policyname = 'tenant_isolation'
                   AND p.qual = '(data_tenant_id = wyrd.current_tenant())'
                   AND p.with_check = '(data_tenant_id = wyrd.current_tenant())'
             )
         FROM pg_class c
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'wyrd'
           AND c.relkind = 'r'
           AND c.relname LIKE $1
         ORDER BY c.relname",
        )
        .bind(like)
        .fetch_all(pool)
        .await
        .expect("RLS metadata query succeeds");

        assert_eq!(
            rows.iter().map(|row| row.0.as_str()).collect::<Vec<_>>(),
            expected_tables
        );

        for (table, rls_enabled, rls_forced, policy_exists) in rows {
            assert!(rls_enabled, "{table} must enable row-level security");
            assert!(rls_forced, "{table} must force row-level security");
            assert!(
                policy_exists,
                "{table} must have the tenant_isolation RLS policy"
            );
        }
    }

    async fn insert_tenant(pool: &PgPool, data_tenant_id: DataTenantId, slug: &str) {
        sqlx::query(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
         VALUES ($1, $2, $3, 'active')",
        )
        .bind(data_tenant_id.as_uuid())
        .bind(slug)
        .bind(slug)
        .execute(pool)
        .await
        .expect("tenant inserts");
    }

    async fn insert_auth_user(
        pool: &PgPool,
        data_tenant_id: DataTenantId,
        id: Uuid,
        email_tag: &str,
    ) {
        sqlx::query(
            "INSERT INTO wyrd.auth_users (id, data_tenant_id, email, auth_type, status)
         VALUES ($1, $2, $3, 'password', 'active')",
        )
        .bind(id)
        .bind(data_tenant_id.as_uuid())
        .bind(format!("{}-{email_tag}@example.com", id.simple()))
        .execute(pool)
        .await
        .expect("auth user inserts");
    }

    async fn insert_refresh_token(
        pool: &PgPool,
        data_tenant_id: DataTenantId,
        id: Uuid,
        principal_id: Uuid,
        token_hash: &str,
    ) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
        sqlx::query(
            "INSERT INTO wyrd.auth_refresh_tokens
             (id, data_tenant_id, principal_kind, principal_id, token_hash, expires_at)
         VALUES ($1, $2, 'user', $3, $4, now() + interval '1 day')",
        )
        .bind(id)
        .bind(data_tenant_id.as_uuid())
        .bind(principal_id)
        .bind(token_hash)
        .execute(pool)
        .await
    }

    async fn cleanup_refresh_token_test_rows(
        pool: &PgPool,
        tenant_a: DataTenantId,
        tenant_b: DataTenantId,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM wyrd.auth_refresh_tokens WHERE data_tenant_id IN ($1, $2)")
            .bind(tenant_a.as_uuid())
            .bind(tenant_b.as_uuid())
            .execute(pool)
            .await?;
        sqlx::query("DELETE FROM wyrd.auth_users WHERE data_tenant_id IN ($1, $2)")
            .bind(tenant_a.as_uuid())
            .bind(tenant_b.as_uuid())
            .execute(pool)
            .await?;
        sqlx::query(
            "DELETE FROM wyrd.auth_authorization_revisions WHERE data_tenant_id IN ($1, $2)",
        )
        .bind(tenant_a.as_uuid())
        .bind(tenant_b.as_uuid())
        .execute(pool)
        .await?;
        sqlx::query("DELETE FROM platform.tenants WHERE data_tenant_id IN ($1, $2)")
            .bind(tenant_a.as_uuid())
            .bind(tenant_b.as_uuid())
            .execute(pool)
            .await?;

        Ok(())
    }

    async fn cleanup_auth_test_rows(
        pool: &PgPool,
        tenants: &[DataTenantId],
    ) -> Result<(), sqlx::Error> {
        let tenant_ids = tenants
            .iter()
            .map(wyrd_spec::DataTenantId::as_uuid)
            .collect::<Vec<_>>();

        sqlx::query("DELETE FROM wyrd.auth_user_identities WHERE data_tenant_id = ANY($1)")
            .bind(&tenant_ids)
            .execute(pool)
            .await?;
        sqlx::query("DELETE FROM wyrd.auth_users WHERE data_tenant_id = ANY($1)")
            .bind(&tenant_ids)
            .execute(pool)
            .await?;
        sqlx::query("DELETE FROM wyrd.auth_authorization_revisions WHERE data_tenant_id = ANY($1)")
            .bind(&tenant_ids)
            .execute(pool)
            .await?;
        sqlx::query("DELETE FROM platform.tenants WHERE data_tenant_id = ANY($1)")
            .bind(&tenant_ids)
            .execute(pool)
            .await?;

        Ok(())
    }

    async fn cleanup_storage_test_rows(
        pool: &PgPool,
        tenants: &[DataTenantId],
    ) -> Result<(), sqlx::Error> {
        let tenant_ids = tenants
            .iter()
            .map(wyrd_spec::DataTenantId::as_uuid)
            .collect::<Vec<_>>();

        sqlx::query("DELETE FROM wyrd.storage_idempotency_keys WHERE data_tenant_id = ANY($1)")
            .bind(&tenant_ids)
            .execute(pool)
            .await?;
        sqlx::query("DELETE FROM wyrd.storage_multipart_uploads WHERE data_tenant_id = ANY($1)")
            .bind(&tenant_ids)
            .execute(pool)
            .await?;
        sqlx::query("DELETE FROM platform.tenants WHERE data_tenant_id = ANY($1)")
            .bind(&tenant_ids)
            .execute(pool)
            .await?;

        Ok(())
    }
}
