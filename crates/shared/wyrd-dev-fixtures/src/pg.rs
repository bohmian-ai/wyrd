//! Shared Postgres fixtures for SQL integration tests.

use std::collections::BTreeSet;
use std::collections::hash_map::DefaultHasher;
use std::env;
use std::hash::{Hash, Hasher};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use sqlx::{AssertSqlSafe, PgPool};
use url::Url;
use vala_sql::ValaPostgres;
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::Attribution;
use wyrd_sql::dsn::ResolvedDsns;
use wyrd_sql::pool::build_pool;
use wyrd_sql::row_types::auth::HumanConnectionBinding;
use wyrd_sql::{
    MIGRATION_LEASE_WAIT, OperatorPool, PoolConfig, SqlError, TenantConn, WyrdPostgres,
};

static TEST_DB_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Login that owns every test database and migrates it, as a deployment's
/// platform login does. `with-test-postgres.sh` creates it.
const PLATFORM_LOGIN: &str = "wyrd_platform";
/// Per-database setup a DBA performs for a two-login deployment.
const DATABASE_SETUP: &str = include_str!("../../../../scripts/postgres/test-database-setup.sql");
/// The prospective `verification_retirement` migration, which no migration
/// sequence registers.
const VERIFICATION_RETIREMENT: &str =
    include_str!("../../../wyrd/wyrd-sql/prospective/verification_retirement.sql");
/// Pre-migrated template database cloned by [`TestDatabase::create`].
///
/// Created lazily once per Postgres server under [`TEST_TEMPLATE_LOCK_KEY`] so
/// concurrent test processes share one migration run while keeping every test's
/// ephemeral database completely isolated.
const TEST_TEMPLATE_DATABASE: &str = "wyrd_test_template";
/// Session advisory lock key (`"wyrdtmpl"` in ASCII) serializing lazy creation
/// and `CREATE DATABASE ... TEMPLATE` clones of [`TEST_TEMPLATE_DATABASE`].
const TEST_TEMPLATE_LOCK_KEY: i64 = 0x7779_7264_746d_706c;

/// Every node of an `EXPLAIN (FORMAT JSON)` `plan`, depth first.
#[must_use]
pub fn plan_nodes(plan: &Value) -> Vec<&Value> {
    let mut all = Vec::new();
    let mut stack = vec![&plan[0]["Plan"]];
    while let Some(node) = stack.pop() {
        all.push(node);
        stack.extend(node["Plans"].as_array().into_iter().flatten());
    }
    all
}

/// The distinct indexes `plan` reads, in name order, after asserting it reads
/// no table sequentially and, when `ordered`, never sorts.
///
/// # Panics
/// Panics when the plan scans a table sequentially, or sorts when `ordered`.
#[must_use]
pub fn plan_indexes(plan: &Value, ordered: bool) -> Vec<&str> {
    let nodes = plan_nodes(plan);
    let has = |kind: &str| nodes.iter().any(|node| node["Node Type"] == kind);
    assert!(!has("Seq Scan"), "the plan scans a table: {plan}");
    assert!(
        !ordered || !(has("Sort") || has("Incremental Sort")),
        "the plan sorts: {plan}"
    );
    nodes
        .iter()
        .filter_map(|node| node["Index Name"].as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Return the bound tenant's Active human connection binding, seeding a public
/// Active connection when the tenant has none.
///
/// Every human session is bound to the exact connection revision it logged in
/// through, and issuance refuses one whose connection is not Active. Tests
/// that mint or rotate human sessions without driving a provider use this to
/// give the session a real, Active connection to belong to.
///
/// # Errors
/// Returns [`SqlError`] when the read or insert fails.
pub async fn seed_active_human_connection(
    conn: &mut TenantConn<'_>,
) -> Result<HumanConnectionBinding, SqlError> {
    sqlx::query_as::<_, HumanConnectionBinding>(
        "WITH existing AS (
             SELECT connection_id, revision AS connection_revision
               FROM wyrd.auth_human_connections
              WHERE state = 'Active' AND removed_at IS NULL),
         inserted AS (
             INSERT INTO wyrd.auth_human_connections (
                 connection_id, data_tenant_id, revision, state, issuer_url, client_id,
                 client_auth, claim_mapping, group_role_map, jwks_ttl_secs, jwks_uri)
             SELECT $1, $2,
                    (SELECT COALESCE(max(revision), 0) + 1 FROM wyrd.auth_human_connections),
                    'Active', 'https://idp.fixture.test', 'wyrd-fixture', 'Public',
                    '{\"subject\": \"sub\"}'::jsonb, '{}'::jsonb, 300,
                    'https://idp.fixture.test/jwks'
              WHERE NOT EXISTS (SELECT 1 FROM existing)
             RETURNING connection_id, revision AS connection_revision)
         SELECT connection_id, connection_revision FROM existing
         UNION ALL
         SELECT connection_id, connection_revision FROM inserted",
    )
    .bind(uuid::Uuid::now_v7())
    .bind(conn.data_tenant_id().as_uuid())
    .fetch_one(&mut **conn.transaction())
    .await
    .map_err(SqlError::from)
}

/// Grant `subject` exactly `permissions`: each becomes one custom role
/// holding its operation, bound at its scope. Advances the tenant's
/// authorization revision once.
///
/// Authority lives only in bindings, so tests that need an account to hold
/// specific permissions seed them the way an administrator would.
///
/// # Errors
/// Returns [`SqlError`] when a write fails.
///
/// # Panics
/// Never in practice: each role is named `test_` and a UUID's 32 hex digits,
/// which always satisfies the role-name rule.
pub async fn bind_test_permissions(
    conn: &mut TenantConn<'_>,
    subject: wyrd_sql::queries::auth::SubjectColumns,
    permissions: &[wyrd_spec::auth::Permission],
) -> Result<(), SqlError> {
    use wyrd_sql::queries::auth::{
        advance_authorization_revision, insert_role, insert_role_binding,
    };
    for permission in permissions {
        let role_id = uuid::Uuid::now_v7();
        let operations = serde_json::json!([{
            "resource": permission.resource,
            "action": permission.action,
        }]);
        insert_role(
            conn,
            role_id,
            &wyrd_runtime::RoleRef::new(&format!("test_{}", role_id.simple()))
                .expect("a hex role suffix keeps the name valid"),
            &operations,
            false,
        )
        .await?;
        insert_role_binding(
            conn,
            uuid::Uuid::now_v7(),
            role_id,
            subject,
            &permission.scope,
            wyrd_spec::auth::RoleSource::Direct,
        )
        .await?;
    }
    advance_authorization_revision(conn).await?;
    Ok(())
}

/// Per-test Postgres fixture backed by a fixture-owned database.
pub struct PgFixture {
    /// Runtime Wyrd handle that opens RLS-bound tenant transactions.
    wyrd: WyrdPostgres,
    /// Runtime Vala handle that opens tenant transactions for analytical state.
    vala: ValaPostgres,
    /// Cross-tenant handle used only for fixture setup and operator assertions.
    operator_pool: OperatorPool,
    /// Catalog-role DSN used by embedded Iceberg catalog fixtures.
    catalog_dsn: SecretString,
    /// Tenant seeded when this fixture starts.
    data_tenant_id: DataTenantId,
    /// Human-readable slug associated with the seeded tenant.
    tenant_slug: String,
    /// Shared cluster-administrator pool on this database, retained for raw
    /// assertion probes that row-level security and grants must not limit.
    ///
    /// Callers receive cheap clones and must drop them normally. They must not
    /// call [`PgPool::close`] because SQLx closes the shared pool across every
    /// clone. This field precedes `test_db` so the pool owner drops before the
    /// ephemeral database is forcibly removed.
    assertion_pool: PgPool,
    /// Database owner whose drop implementation cleans up the isolated database.
    test_db: TestDatabase,
}

/// Errors returned while starting a shared Postgres fixture.
#[derive(Debug, thiserror::Error)]
pub enum FixtureError {
    /// SQL layer failed.
    #[error("sql layer failed: {0}")]
    Sql(#[from] SqlError),
}

impl PgFixture {
    /// Create an isolated test database and seed one deterministic test tenant row.
    ///
    /// # Errors
    /// Returns [`FixtureError`] when database creation, migration, or seed insert fails.
    pub async fn start() -> Result<Self, FixtureError> {
        let data_tenant_id = DataTenantId::new_v7();
        let tenant_slug = "test-tenant-1".to_owned();

        Self::start_seeded(TestDatabase::create().await?, data_tenant_id, tenant_slug).await
    }

    /// [`Self::start`] on a database that also has the prospective
    /// `verification_retirement` migration, which no other fixture sees.
    ///
    /// Every runtime handle of this fixture, its copies and the processes it
    /// connects runs that schema's statements. [`Self::attach`] does not: it
    /// is told only a database name.
    ///
    /// # Errors
    /// Returns [`FixtureError`] when database creation, either migration, or
    /// seed insert fails.
    pub async fn start_with_verification_retirement() -> Result<Self, FixtureError> {
        let mut test_db = TestDatabase::create().await?;
        test_db.retire_verification().await?;
        Self::start_seeded(test_db, DataTenantId::new_v7(), "test-tenant-1".to_owned()).await
    }

    /// Start a fixture with a caller-supplied tenant slug.
    ///
    /// The tenant isolation key is still generated as a UUIDv7
    /// [`DataTenantId`].
    ///
    /// # Errors
    /// Returns [`FixtureError`] when fixture startup or tenant seeding fails.
    pub async fn start_with_slug(slug: impl Into<String>) -> Result<Self, FixtureError> {
        Self::start_seeded(
            TestDatabase::create().await?,
            DataTenantId::new_v7(),
            slug.into(),
        )
        .await
    }

    /// Binds to a fixture database another process created and seeded.
    ///
    /// Multi-process harnesses need every child to reach the same database as
    /// its parent without recreating, re-migrating, or re-seeding it, and
    /// without dropping it when the child exits. The caller supplies the
    /// database name, tenant identity, and slug the creating process published.
    ///
    /// # Errors
    /// Returns [`FixtureError`] when DSN resolution or pool construction fails,
    /// or the platform-admin capability is unavailable.
    pub async fn attach(
        database_name: String,
        data_tenant_id: DataTenantId,
        tenant_slug: String,
    ) -> Result<Self, FixtureError> {
        let test_db = TestDatabase::attach(database_name).map_err(FixtureError::from)?;
        let handles = test_db.connect_handles().await?;
        let resolved = test_db.resolved_dsns()?;
        let assertion_pool = test_db.superuser_pool().await?;
        Ok(Self {
            operator_pool: handles.operator_pool,
            wyrd: handles.wyrd,
            vala: handles.vala,
            catalog_dsn: resolved.catalog(),
            data_tenant_id,
            tenant_slug,
            assertion_pool,
            test_db,
        })
    }

    /// Copies this whole database, as it is now, into one of its own: a backup
    /// a restore journey can serve later, whatever happens to this one.
    ///
    /// Postgres copies only a database nobody is connected to, so every
    /// connection to it is ended first. Stop the server that uses it; this
    /// fixture's own pools reconnect.
    ///
    /// # Errors
    /// Returns [`FixtureError`] when the copy is refused or its pools cannot
    /// connect.
    pub async fn back_up(&self) -> Result<Self, FixtureError> {
        let test_db = self.test_db.copy().await?;
        // Pools hand out a connection used within the last second unchecked;
        // past that they notice it was ended and open another.
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        let handles = test_db.connect_handles().await?;
        Ok(Self {
            operator_pool: handles.operator_pool,
            wyrd: handles.wyrd,
            vala: handles.vala,
            catalog_dsn: test_db.resolved_dsns()?.catalog(),
            data_tenant_id: self.data_tenant_id,
            tenant_slug: self.tenant_slug.clone(),
            assertion_pool: test_db.superuser_pool().await?,
            test_db,
        })
    }

    /// Returns the name of the database this fixture is bound to.
    ///
    /// Multi-process harnesses publish it to their children so every replica
    /// attaches to the same database rather than creating its own.
    #[must_use]
    pub fn database_name(&self) -> &str {
        &self.test_db.name
    }

    /// Open a tenant-scoped transaction bound to the seeded tenant.
    ///
    /// # Errors
    /// Returns [`SqlError`] when acquiring or binding the transaction fails.
    pub async fn tenant_conn(&self) -> Result<TenantConn<'_>, SqlError> {
        self.tenant_conn_for(self.data_tenant_id).await
    }

    /// Open a tenant-scoped transaction bound to a caller-supplied tenant.
    ///
    /// # Errors
    /// Returns [`SqlError`] when acquiring or binding the transaction fails.
    pub async fn tenant_conn_for(
        &self,
        data_tenant_id: DataTenantId,
    ) -> Result<TenantConn<'_>, SqlError> {
        self.wyrd.tenant_conn(data_tenant_id).await
    }

    /// Borrow the real control-plane handle.
    #[must_use]
    pub fn wyrd_postgres(&self) -> &WyrdPostgres {
        &self.wyrd
    }

    /// Borrow the real Vala warehouse handle.
    #[must_use]
    pub fn vala_postgres(&self) -> &ValaPostgres {
        &self.vala
    }

    /// Build independent runtime pools for one simulated Wyrd process.
    ///
    /// Cluster fixtures share the migrated database and durable data, but each
    /// simulated process must own its own app, platform-admin, and Vala SQLx
    /// pools just as separately started production processes do.
    ///
    /// # Errors
    ///
    /// Returns [`SqlError`] when the fixture database DSNs cannot be resolved
    /// or either fresh runtime pool graph cannot connect.
    pub async fn fresh_runtime_handles(&self) -> Result<(WyrdPostgres, ValaPostgres), SqlError> {
        let dsns = self.runtime_dsns()?;
        let wyrd = self.test_db.connect_wyrd(&dsns).await?;
        let vala = ValaPostgres::connect_from_dsns(&dsns).await?;
        Ok((wyrd, vala))
    }

    /// The serving DSNs [`Self::fresh_runtime_handles`] connects with, so a
    /// test can route a process's runtime pools through a network fault
    /// before connecting them itself.
    ///
    /// # Errors
    ///
    /// Returns [`SqlError::InvariantViolation`] when the serving DSNs are
    /// unset or cannot be pointed at the fixture database.
    pub fn runtime_dsns(&self) -> Result<ResolvedDsns, SqlError> {
        self.test_db.resolved_dsns()
    }

    /// Borrow the RLS-scoped tenant pool.
    #[must_use]
    pub fn app_pool(&self) -> &PgPool {
        self.wyrd.app_pool()
    }

    /// Borrow the audited cross-tenant operator handle.
    #[must_use]
    pub fn operator_pool(&self) -> &OperatorPool {
        &self.operator_pool
    }

    /// Borrow the fixture database's Bifrost catalog DSN.
    #[must_use]
    pub fn catalog_dsn(&self) -> &SecretString {
        &self.catalog_dsn
    }

    /// Return the fixture's tenant isolation key.
    #[must_use]
    pub fn data_tenant_id(&self) -> DataTenantId {
        self.data_tenant_id
    }

    /// Seed an additional active tenant row and return its isolation key.
    ///
    /// **Test-only fixture — never runs on a real server boot.** This method is
    /// only available behind the `pg` feature, which is a dev-dependency of
    /// `wyrd-server` and is never compiled into a production binary.
    ///
    /// The fixture seeds one tenant at boot; multi-tenant isolation tests call
    /// this to provision a second tenant so two distinct [`TenantConn`] handles
    /// can prove RLS scoping. The row is written through the platform
    /// operator pool, matching the boot seed path.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the tenant insert fails.
    pub async fn seed_additional_tenant(&self, slug: &str) -> Result<DataTenantId, SqlError> {
        let data_tenant_id = DataTenantId::new_v7();
        seed_tenant(&self.operator_pool, &self.wyrd, data_tenant_id, slug).await?;
        Ok(data_tenant_id)
    }

    /// Return the fixture's seeded tenant slug.
    #[must_use]
    pub fn tenant_slug(&self) -> &str {
        &self.tenant_slug
    }

    /// Seed an additional active tenant row with a caller-supplied isolation key.
    ///
    /// Use this when a test needs a tenant with a **specific** [`DataTenantId`]
    /// (e.g., a UUID carried across a serialized
    /// payload). For tests that only need a second distinct tenant, prefer
    /// [`seed_additional_tenant`][Self::seed_additional_tenant], which generates a
    /// fresh UUIDv7.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the tenant insert fails.
    pub async fn seed_additional_tenant_with_uuid(
        &self,
        data_tenant_id: DataTenantId,
        slug: &str,
    ) -> Result<(), SqlError> {
        seed_tenant(&self.operator_pool, &self.wyrd, data_tenant_id, slug).await
    }

    /// Clone the fixture-owned pool connected to this database as the cluster
    /// superuser.
    ///
    /// Use this pool in test assertions that need to read or change state
    /// across all tenants without RLS or grants in the way. Postgres exempts a
    /// superuser from every policy, which is why serving boot refuses one;
    /// serving code never holds this pool.
    ///
    /// The fixture retains this pool for its full lifetime so repeated probes
    /// do not create new SQLx pool graphs. Callers must drop returned clones
    /// normally and never call [`PgPool::close`], which closes the shared pool
    /// for every clone.
    ///
    /// # Errors
    /// The result remains fallible for API compatibility. Pool construction
    /// errors are returned by fixture startup, so this method returns `Ok`
    /// after a fixture has started successfully.
    pub fn superuser_pool(&self) -> Result<PgPool, FixtureError> {
        Ok(self.assertion_pool.clone())
    }

    /// Serve `test_db` and seed the requested tenant identity in it.
    ///
    /// # Errors
    /// Returns [`FixtureError`] when role-handle construction or tenant
    /// seeding fails.
    async fn start_seeded(
        test_db: TestDatabase,
        data_tenant_id: DataTenantId,
        tenant_slug: String,
    ) -> Result<Self, FixtureError> {
        let handles = test_db.connect_handles().await?;
        let catalog_dsn = test_db.resolved_dsns()?.catalog();
        let assertion_pool = test_db.superuser_pool().await?;
        seed_tenant(
            &handles.operator_pool,
            &handles.wyrd,
            data_tenant_id,
            &tenant_slug,
        )
        .await?;

        Ok(Self {
            operator_pool: handles.operator_pool,
            wyrd: handles.wyrd,
            vala: handles.vala,
            catalog_dsn,
            data_tenant_id,
            tenant_slug,
            assertion_pool,
            test_db,
        })
    }
}

/// An isolated, fixture-owned database with no migration applied.
///
/// Upgrade tests use it to stop the schema at a chosen historical version,
/// stage legacy rows, and then prove how a later migration treats them. The
/// database is dropped when this value drops.
pub struct UnmigratedDatabase {
    /// Platform-login operator pool on the empty database. Precedes `_test_db`
    /// so it drops before the database is removed.
    migrator: PgPool,
    /// Database owner whose drop removes the isolated database.
    test_db: TestDatabase,
}

impl UnmigratedDatabase {
    /// Create an empty isolated database and connect the platform login to it.
    ///
    /// # Errors
    /// Returns [`FixtureError`] when the test DSNs are unset or invalid, or the
    /// database cannot be created, granted, or connected.
    pub async fn create() -> Result<Self, FixtureError> {
        let test_db = TestDatabase::create_empty().await?;
        let migrator = test_db.owner_pool().await?;
        Ok(Self { migrator, test_db })
    }

    /// The platform-login operator pool, which owns DDL on this database.
    #[must_use]
    pub fn migrator_pool(&self) -> &PgPool {
        &self.migrator
    }

    /// The platform-login URL of this database, for a deployment process
    /// that migrates and serves it as `WYRD_DATABASE_URL`.
    ///
    /// The URL stays valid only while this value is alive; dropping it
    /// removes the database.
    ///
    /// # Errors
    /// Returns [`FixtureError`] when the serving DSNs are unset or cannot be
    /// rewritten for this database.
    pub fn url(&self) -> Result<SecretString, FixtureError> {
        Ok(self.test_db.resolved_dsns()?.platform_login().clone())
    }
}

/// Owns one ephemeral database and the admin authority required to clean it up.
struct TestDatabase {
    /// Unique database name allocated for this fixture instance.
    name: String,
    /// Neutral cluster-admin DSN used only for database lifecycle operations.
    admin_dsn: SecretString,
    /// Whether dropping this handle also drops the database.
    ///
    /// A multi-process fixture has one creator and several attached readers of
    /// the same database. Only the creator may drop it; an attached handle that
    /// dropped the database would pull it out from under its siblings.
    owned: bool,
    /// Whether this database has the prospective `verification_retirement`
    /// migration.
    verification_retired: bool,
}

struct TestDbHandles {
    /// Runtime Wyrd handle for tenant-scoped fixture operations.
    wyrd: WyrdPostgres,
    /// Runtime Vala handle for tenant-scoped analytical fixture operations.
    vala: ValaPostgres,
    /// Cross-tenant operator capability required during fixture seeding.
    operator_pool: OperatorPool,
}

impl TestDatabase {
    /// Creates an isolated, migrated database by cloning
    /// [`TEST_TEMPLATE_DATABASE`].
    ///
    /// The template database is lazily created, granted with
    /// [`DATABASE_SETUP`], and migrated through the platform login once per
    /// Postgres server under [`TEST_TEMPLATE_LOCK_KEY`], then cloned via
    /// `CREATE DATABASE ... TEMPLATE` while holding the same session lock so
    /// concurrent test processes never race on template initialization or
    /// Postgres's exclusive template-copy check.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the admin DSN is missing or invalid, template
    /// initialization or migration fails, or cloning the ephemeral database
    /// fails.
    async fn create() -> Result<Self, SqlError> {
        let admin_dsn = test_database_admin_dsn("wyrd")?;
        let name = unique_database_name();
        let admin_pool = build_pool(admin_dsn.expose_secret(), PoolConfig::migrator_defaults())
            .await
            .map_err(SqlError::Connect)?;
        let created = Self::clone_from_template(&admin_pool, &admin_dsn, &name).await;
        admin_pool.close().await;
        created?;
        Ok(Self {
            name,
            admin_dsn,
            owned: true,
            verification_retired: false,
        })
    }

    /// Applies the prospective `verification_retirement` migration as the
    /// platform login, which owns every object it changes, in one transaction.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the platform pool cannot connect or the
    /// migration fails.
    async fn retire_verification(&mut self) -> Result<(), SqlError> {
        let owner = self.owner_pool().await?;
        let applied = sqlx::raw_sql(VERIFICATION_RETIREMENT).execute(&owner).await;
        owner.close().await;
        applied.map_err(SqlError::from)?;
        self.verification_retired = true;
        Ok(())
    }

    /// Connect the Wyrd serving handle whose statements match this database's
    /// schema.
    ///
    /// # Errors
    /// Returns [`SqlError`] when a pool cannot connect.
    async fn connect_wyrd(&self, dsns: &ResolvedDsns) -> Result<WyrdPostgres, SqlError> {
        let wyrd = WyrdPostgres::connect_from_dsns(dsns).await?;
        Ok(if self.verification_retired {
            wyrd.on_verification_retirement()
        } else {
            wyrd
        })
    }

    /// Copies this database into a new one the caller owns, ending every
    /// connection to it first.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the admin connection fails or Postgres
    /// refuses the copy.
    async fn copy(&self) -> Result<Self, SqlError> {
        let name = unique_database_name();
        let admin_pool = build_pool(
            self.admin_dsn.expose_secret(),
            PoolConfig::migrator_defaults(),
        )
        .await
        .map_err(SqlError::Connect)?;
        let copied = async {
            sqlx::query(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1",
            )
            .bind(&self.name)
            .execute(&admin_pool)
            .await?;
            sqlx::query(AssertSqlSafe(format!(
                "CREATE DATABASE {name} OWNER {PLATFORM_LOGIN} TEMPLATE {}",
                self.name
            )))
            .execute(&admin_pool)
            .await
        }
        .await;
        admin_pool.close().await;
        copied.map_err(SqlError::from)?;
        Ok(Self {
            name,
            admin_dsn: self.admin_dsn.clone(),
            owned: true,
            verification_retired: self.verification_retired,
        })
    }

    /// Acquire [`TEST_TEMPLATE_LOCK_KEY`] on one admin session, lazily
    /// initialize [`TEST_TEMPLATE_DATABASE`] if absent, and clone it into
    /// `name`.
    ///
    /// # Errors
    /// Returns [`SqlError`] when acquiring the admin connection or advisory
    /// lock fails, template setup or migration fails, or `CREATE DATABASE`
    /// fails.
    async fn clone_from_template(
        admin_pool: &PgPool,
        admin_dsn: &SecretString,
        name: &str,
    ) -> Result<(), SqlError> {
        let mut conn = admin_pool.acquire().await.map_err(SqlError::from)?;
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(TEST_TEMPLATE_LOCK_KEY)
            .execute(&mut *conn)
            .await
            .map_err(SqlError::from)?;

        let result: Result<(), SqlError> = async {
            let template_exists: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname = $1)")
                    .bind(TEST_TEMPLATE_DATABASE)
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(SqlError::from)?;

            if !template_exists {
                Self::initialize_template(&mut conn, admin_dsn).await?;
            }

            sqlx::query(AssertSqlSafe(format!(
                "CREATE DATABASE {name} OWNER {PLATFORM_LOGIN} TEMPLATE {TEST_TEMPLATE_DATABASE}"
            )))
            .execute(&mut *conn)
            .await
            .map_err(SqlError::from)?;
            Ok(())
        }
        .await;

        let unlock_result = sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(TEST_TEMPLATE_LOCK_KEY)
            .execute(&mut *conn)
            .await
            .map_err(SqlError::from);
        drop(conn);

        result?;
        unlock_result.map(|_| ())
    }

    /// Create [`TEST_TEMPLATE_DATABASE`], apply [`DATABASE_SETUP`], and run
    /// Wyrd and Vala migrations through the platform login.
    ///
    /// Caller must hold [`TEST_TEMPLATE_LOCK_KEY`] on `conn`. Every connection
    /// opened against [`TEST_TEMPLATE_DATABASE`] is closed and confirmed absent
    /// from `pg_stat_activity` before returning so Postgres allows
    /// `CREATE DATABASE ... TEMPLATE`. If setup or migration fails partway
    /// through, the partially initialized template is dropped so later callers
    /// retry cleanly.
    ///
    /// # Errors
    /// Returns [`SqlError`] when template creation, setup, migration, or
    /// backend drain fails.
    async fn initialize_template(
        conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
        admin_dsn: &SecretString,
    ) -> Result<(), SqlError> {
        sqlx::query(AssertSqlSafe(format!(
            "CREATE DATABASE {TEST_TEMPLATE_DATABASE} OWNER {PLATFORM_LOGIN}"
        )))
        .execute(&mut **conn)
        .await
        .map_err(SqlError::from)?;

        let template = Self {
            name: TEST_TEMPLATE_DATABASE.to_owned(),
            admin_dsn: admin_dsn.clone(),
            owned: false,
            verification_retired: false,
        };

        let setup_and_migrate = async {
            let superuser = template.superuser_pool().await?;
            let setup = sqlx::raw_sql(DATABASE_SETUP)
                .execute(&superuser)
                .await
                .map_err(SqlError::from);
            superuser.close().await;
            setup?;
            template.migrate().await
        }
        .await;

        if let Err(error) = setup_and_migrate {
            let _ = sqlx::query(AssertSqlSafe(format!(
                "DROP DATABASE IF EXISTS {TEST_TEMPLATE_DATABASE} WITH (FORCE)"
            )))
            .execute(&mut **conn)
            .await;
            return Err(error);
        }

        for _ in 0..50 {
            let has_backends: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                     SELECT 1
                       FROM pg_stat_activity
                      WHERE datname = $1
                        AND pid <> pg_backend_pid()
                 )",
            )
            .bind(TEST_TEMPLATE_DATABASE)
            .fetch_one(&mut **conn)
            .await
            .map_err(SqlError::from)?;
            if !has_backends {
                break;
            }
            sqlx::query("SELECT pg_sleep(0.01)")
                .execute(&mut **conn)
                .await
                .map_err(SqlError::from)?;
        }

        Ok(())
    }

    /// Creates an isolated database owned by [`PLATFORM_LOGIN`] and performs
    /// the DBA's per-database setup ([`DATABASE_SETUP`]) without applying
    /// migrations.
    ///
    /// # Errors
    /// Returns [`SqlError`] when database creation or setup fails.
    async fn create_empty() -> Result<Self, SqlError> {
        let admin_dsn = test_database_admin_dsn("wyrd")?;
        let name = unique_database_name();
        let admin_pool = build_pool(admin_dsn.expose_secret(), PoolConfig::migrator_defaults())
            .await
            .map_err(SqlError::Connect)?;
        let created = sqlx::query(AssertSqlSafe(format!(
            "CREATE DATABASE {name} OWNER {PLATFORM_LOGIN}"
        )))
        .execute(&admin_pool)
        .await
        .map_err(SqlError::from);
        admin_pool.close().await;
        created?;

        let test_db = Self {
            name,
            admin_dsn,
            owned: true,
            verification_retired: false,
        };
        let superuser = test_db.superuser_pool().await?;
        let setup = sqlx::raw_sql(DATABASE_SETUP)
            .execute(&superuser)
            .await
            .map_err(SqlError::from);
        superuser.close().await;
        setup?;
        Ok(test_db)
    }

    /// Binds to an already-created, already-migrated fixture database.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the admin DSN cannot be resolved from the
    /// environment.
    fn attach(name: String) -> Result<Self, SqlError> {
        let admin_dsn = test_database_admin_dsn("wyrd")?;
        Ok(Self {
            name,
            admin_dsn,
            owned: false,
            verification_retired: false,
        })
    }

    /// Connect the typed serving handles of a migrated fixture database and
    /// prove it is ready to serve, as serving boot does.
    ///
    /// # Errors
    /// Returns [`SqlError`] when DSN resolution, pool construction, or either
    /// schema readiness check fails.
    async fn connect_handles(&self) -> Result<TestDbHandles, SqlError> {
        let dsns = self.resolved_dsns()?;
        let wyrd = self.connect_wyrd(&dsns).await?;
        let vala = ValaPostgres::connect_from_dsns(&dsns).await?;
        wyrd.validate_schema().await?;
        let operator_pool = wyrd
            .operator_pool()
            .ok_or_else(|| SqlError::InvariantViolation {
                detail: "serving handles always carry a platform-admin pool".to_owned(),
            })?;
        vala.validate_schema(&operator_pool).await?;
        Ok(TestDbHandles {
            wyrd,
            vala,
            operator_pool,
        })
    }

    /// Apply Wyrd then Vala migrations through a transient platform-login
    /// pool, under one migration lease as `wyrd-server migrate` does.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the platform pool cannot connect, the lease
    /// cannot be acquired or released, or either migration set fails.
    async fn migrate(&self) -> Result<(), SqlError> {
        let owner = self.owner_pool().await?;
        let result: Result<(), SqlError> = async {
            let mut lease = OperatorPool::from(owner.clone())
                .migration_lease(MIGRATION_LEASE_WAIT)
                .await?;
            let migrated = async {
                wyrd_sql::migrate(&mut lease).await?;
                vala_sql::migrate(&mut lease).await
            }
            .await;
            let released = lease.release().await;
            migrated.and(released)
        }
        .await;
        owner.close().await;
        result
    }

    /// Open an operator pool on this fixture database as the platform login,
    /// which owns it and every migrated object.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the serving DSNs cannot be resolved or the
    /// pool cannot connect.
    async fn owner_pool(&self) -> Result<PgPool, SqlError> {
        build_pool(
            self.resolved_dsns()?.platform().expose_secret(),
            PoolConfig::migrator_defaults(),
        )
        .await
        .map_err(SqlError::Connect)
    }

    /// Open a pool on this fixture database as the cluster superuser.
    ///
    /// # Errors
    /// Returns [`SqlError`] when the admin DSN cannot be rewritten or the pool
    /// cannot connect.
    async fn superuser_pool(&self) -> Result<PgPool, SqlError> {
        let dsn = database_dsn(&self.admin_dsn, &self.name)?;
        // A backup ends its connections, so an idle one is checked before use.
        let config = PoolConfig {
            test_before_acquire: true,
            ..PoolConfig::migrator_defaults()
        };
        build_pool(dsn.expose_secret(), config)
            .await
            .map_err(SqlError::Connect)
    }

    /// Point the serving DSNs from the environment at this fixture database.
    ///
    /// # Errors
    /// Returns [`SqlError::InvariantViolation`] when the serving DSNs are unset
    /// or cannot be rewritten.
    fn resolved_dsns(&self) -> Result<ResolvedDsns, SqlError> {
        let base = ResolvedDsns::from_env().map_err(|error| SqlError::InvariantViolation {
            detail: format!("test DB serving DSN config error: {error}"),
        })?;
        Ok(ResolvedDsns {
            app: database_dsn(&base.app, &self.name)?,
            platform_admin: base
                .platform_admin
                .as_ref()
                .map(|dsn| database_dsn(dsn, &self.name))
                .transpose()?,
        })
    }
}

impl Drop for TestDatabase {
    /// Drops the owned ephemeral database through the neutral admin connection.
    ///
    /// An attached handle owns nothing and returns immediately, leaving the
    /// database to the process that created it.
    fn drop(&mut self) {
        if !self.owned {
            return;
        }
        let database_name = self.name.clone();
        let admin_dsn = self.admin_dsn.clone();
        let handle = thread::spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    eprintln!("failed to build test database cleanup runtime: {error}");
                    return;
                }
            };

            runtime.block_on(async move {
                let pool =
                    match build_pool(admin_dsn.expose_secret(), PoolConfig::migrator_defaults())
                        .await
                    {
                        Ok(pool) => pool,
                        Err(error) => {
                            eprintln!("failed to connect for test database cleanup: {error}");
                            return;
                        }
                    };
                let drop_result = sqlx::query(AssertSqlSafe(format!(
                    "DROP DATABASE IF EXISTS {database_name} WITH (FORCE)"
                )))
                .execute(&pool)
                .await;
                pool.close().await;

                if let Err(error) = drop_result {
                    eprintln!("failed to drop test database {database_name}: {error}");
                }
            });
        });

        if handle.join().is_err() {
            eprintln!("test database cleanup thread panicked");
        }
    }
}

/// Resolves the neutral admin DSN to a specific ephemeral database name.
///
/// # Errors
/// Returns [`SqlError::InvariantViolation`] when the lifecycle-only admin
/// environment variable is unset or the DSN cannot be parsed or rewritten.
fn test_database_admin_dsn(database: &str) -> Result<SecretString, SqlError> {
    let value = env::var("WYRD_TEST_DATABASE_ADMIN_URL").map_err(|_| {
        SqlError::InvariantViolation {
            detail: "test DB env unset (WYRD_TEST_DATABASE_ADMIN_URL); refusing to create or drop fixture database".to_owned(),
        }
    })?;
    database_dsn(&SecretString::from(value), database)
}

fn database_dsn(base: &SecretString, database: &str) -> Result<SecretString, SqlError> {
    let mut url =
        Url::parse(base.expose_secret()).map_err(|error| SqlError::InvariantViolation {
            detail: format!("test DB DSN parse error: {error}"),
        })?;
    url.set_path(database);
    Ok(SecretString::from(url.to_string()))
}

fn unique_database_name() -> String {
    let cwd = env::current_dir()
        .ok()
        .and_then(|path| path.into_os_string().into_string().ok())
        .unwrap_or_else(|| "unknown".to_owned());
    let mut hasher = DefaultHasher::new();
    cwd.hash(&mut hasher);
    let worktree_hash = hasher.finish();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let counter = TEST_DB_COUNTER.fetch_add(1, Ordering::Relaxed);
    let raw = format!(
        "wyrd_test_{worktree_hash:016x}_{:x}_{counter:x}_{now:x}",
        process::id()
    );
    raw.chars().take(63).collect()
}

/// Insert one platform tenant through the fixture's operator capability and
/// provision its SYSTEM principal, as tenant provisioning does in production.
///
/// # Errors
/// Returns [`SqlError`] when Postgres rejects the tenant insert or the SYSTEM
/// provisioning.
async fn seed_tenant(
    operator_pool: &OperatorPool,
    wyrd: &WyrdPostgres,
    data_tenant_id: DataTenantId,
    tenant_slug: &str,
) -> Result<(), SqlError> {
    sqlx::query(
        "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status)
         VALUES ($1, $2, $3, 'active')",
    )
    .bind(data_tenant_id.as_uuid())
    .bind(tenant_slug)
    .bind("Test Tenant")
    .execute(operator_pool.pool())
    .await
    .map_err(SqlError::from)?;
    let mut conn = wyrd.tenant_conn(data_tenant_id).await?;
    wyrd_sql::queries::auth::provision_system_principal(&mut conn, Attribution::unresolved())
        .await?;
    conn.commit().await
}

/// Lists sorted `.sql` migration filenames directly under `dir`.
///
/// # Panics
/// Panics when `dir` cannot be read or contains a non-UTF-8 entry name.
#[must_use]
pub fn migration_sql_files(dir: &std::path::Path) -> Vec<String> {
    let mut files = std::fs::read_dir(dir)
        .expect("migrations directory is readable")
        .map(|entry| {
            entry
                .expect("migration directory entry is readable")
                .file_name()
                .into_string()
                .expect("migration filename is utf-8")
        })
        .filter(|file_name| {
            std::path::Path::new(file_name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("sql"))
        })
        .collect::<Vec<_>>();
    files.sort();
    files
}

/// Asserts that `migrator` embeds at least one migration and matches the
/// sorted `.sql` file count in `files`.
///
/// # Panics
/// Panics when the embedded migration count differs from `files.len()` or
/// when no migrations are embedded.
pub fn assert_migrations_embed_count_matches_files(
    migrator: &sqlx::migrate::Migrator,
    files: &[String],
    crate_name: &str,
) {
    assert_eq!(migrator.migrations.len(), files.len());
    assert!(
        !migrator.migrations.is_empty(),
        "{crate_name} must embed at least one migration"
    );
}

/// Asserts that every `CREATE TABLE` statement across `files` under
/// `migrations_dir` targets one of `owned_schemas`.
///
/// # Panics
/// Panics when a migration file cannot be read or contains a `CREATE TABLE`
/// statement targeting a schema outside `owned_schemas`.
pub fn assert_create_tables_stay_in_owned_schemas(
    migrations_dir: &std::path::Path,
    files: &[String],
    owned_schemas: &[&str],
) {
    let unexpected = files
        .iter()
        .flat_map(|file_name| {
            let path = migrations_dir.join(file_name);
            std::fs::read_to_string(path)
                .expect("migration sql is readable")
                .lines()
                .map(str::trim_start)
                .filter(|line| line.starts_with("CREATE TABLE "))
                .filter(|line| {
                    !owned_schemas
                        .iter()
                        .any(|schema| line.starts_with(&format!("CREATE TABLE {schema}.")))
                })
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();

    assert!(
        unexpected.is_empty(),
        "CREATE TABLE statements must target an owned schema ({owned_schemas:?}): {unexpected:?}"
    );
}

/// Asserts that embedded SQLx migrations have strictly increasing timestamp
/// versions matching their forward-only `snake_case` `.sql` filenames.
///
/// # Panics
/// Panics when any migration version is non-increasing or a filename violates
/// the `<version>_<snake_case>.sql` forward-only naming contract.
pub fn assert_migration_filenames_match_timestamp_versions(
    migrator: &sqlx::migrate::Migrator,
    files: &[String],
) {
    let mut prev_version = 0i64;
    for (migration, file_name) in migrator.migrations.iter().zip(files) {
        let version = migration.version;
        let prefix = format!("{version}_");

        assert!(
            version > prev_version,
            "migration version {version} must be greater than previous {prev_version}"
        );
        prev_version = version;

        assert!(
            file_name.starts_with(&prefix),
            "migration file {file_name} must start with its version {prefix}"
        );
        assert!(
            std::path::Path::new(file_name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("sql")),
            "migration file {file_name} must be forward-only .sql"
        );
        assert!(
            !file_name.ends_with(".up.sql") && !file_name.ends_with(".down.sql"),
            "migration file {file_name} must not use reversible suffixes"
        );
        assert!(
            file_name
                .trim_end_matches(".sql")
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_'),
            "migration file {file_name} must use snake_case"
        );
    }
}

#[cfg(test)]
mod pg_tests {
    use secrecy::{ExposeSecret, SecretString};
    use sqlx::AssertSqlSafe;
    use vala_sql::ValaPostgres;
    use wyrd_sql::WyrdPostgres;
    use wyrd_sql::dsn::ResolvedDsns;

    use super::{PLATFORM_LOGIN, PgFixture, database_dsn};
    use wyrd_spec::DataTenantId;
    use wyrd_sql::PoolConfig;
    use wyrd_sql::SqlError;
    use wyrd_sql::pool::build_pool;
    use wyrd_sql::tenant_conn::CURRENT_TENANT_GUC;

    /// A real fixture migrates, binds tenants, and preserves the database
    /// lifecycle boundary between the DBA and the serving logins.
    #[tokio::test]
    async fn fixture_smoke() {
        let fixture = PgFixture::start().await.expect("fixture starts");

        assert_required_schemas(&fixture).await;
        assert_single_tenant(&fixture).await;
        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        assert!(
            wyrd_sql::queries::auth::system_principal_id(&mut conn)
                .await
                .expect("SYSTEM reads")
                .is_some(),
            "the seeded tenant has an active SYSTEM principal"
        );
        drop(conn);
        assert_seeded_tenant(&fixture, fixture.tenant_slug()).await;
        assert_current_tenant_bound(&fixture).await;
        assert_bare_app_pool_fails_loudly(&fixture).await;
        assert_database_authority_boundary(&fixture).await;
    }

    /// The platform login owns the database and every migrated schema, while
    /// neither serving login can create databases and the tenant login cannot
    /// drop one.
    async fn assert_database_authority_boundary(fixture: &PgFixture) {
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let owner: String = sqlx::query_scalar(
            "SELECT owner.rolname FROM pg_database database \
             JOIN pg_roles owner ON owner.oid=database.datdba WHERE database.datname=$1",
        )
        .bind(&fixture.test_db.name)
        .fetch_one(&superuser)
        .await
        .expect("database owner reads");
        assert_eq!(owner, PLATFORM_LOGIN);
        let schema_owners: Vec<(String, String)> = sqlx::query_as(
            "SELECT namespace.nspname, owner.rolname FROM pg_namespace namespace \
             JOIN pg_roles owner ON owner.oid=namespace.nspowner \
             WHERE namespace.nspname IN ('iceberg_catalog','platform','wyrd','vala') \
             ORDER BY namespace.nspname",
        )
        .fetch_all(&superuser)
        .await
        .expect("migration schema owners read");
        assert_eq!(
            schema_owners,
            ["iceberg_catalog", "platform", "vala", "wyrd"]
                .map(|schema| (schema.to_owned(), PLATFORM_LOGIN.to_owned()))
                .to_vec()
        );

        let serving = fixture
            .test_db
            .resolved_dsns()
            .expect("fixture DSNs resolve");
        for (login, statements) in [
            (
                &serving.app,
                &[
                    "CREATE DATABASE wyrd_forbidden_create",
                    "DROP DATABASE wyrd",
                ][..],
            ),
            (
                serving.platform_login(),
                &["CREATE DATABASE wyrd_forbidden_create"][..],
            ),
        ] {
            let maintenance_dsn = database_dsn(login, "postgres").expect("serving DSN rewrites");
            let pool = build_pool(
                maintenance_dsn.expose_secret(),
                PoolConfig::migrator_defaults(),
            )
            .await
            .expect("serving login connects to maintenance database");
            for statement in statements {
                let error = sqlx::query(AssertSqlSafe(*statement))
                    .execute(&pool)
                    .await
                    .expect_err("serving database lifecycle operation is denied");
                assert_eq!(
                    error
                        .as_database_error()
                        .and_then(sqlx::error::DatabaseError::code)
                        .as_deref(),
                    Some("42501"),
                    "{statement}"
                );
            }
            pool.close().await;
        }
    }

    /// Serving readiness refuses a schema whose migrations drifted, are
    /// missing, or whose tables lost forced row-level security or their exact
    /// policies, and a tenant login widened past row-level security; once
    /// restored, readiness and ordinary tenant and platform work pass again.
    #[tokio::test]
    async fn validate_schema_refuses_drifted_or_unprotected_schemas() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let operator = fixture.operator_pool();
        fixture
            .wyrd_postgres()
            .validate_schema()
            .await
            .expect("freshly migrated Wyrd schema validates");
        fixture
            .vala_postgres()
            .validate_schema(operator)
            .await
            .expect("freshly migrated Vala schema validates");

        for (break_sql, restore_sql, refusal) in [
            (
                "ALTER TABLE wyrd.storage_multipart_uploads NO FORCE ROW LEVEL SECURITY",
                "ALTER TABLE wyrd.storage_multipart_uploads FORCE ROW LEVEL SECURITY",
                "storage_multipart_uploads",
            ),
            (
                "DROP POLICY tenant_isolation ON wyrd.cards",
                "CREATE POLICY tenant_isolation ON wyrd.cards \
                 USING (data_tenant_id = wyrd.current_tenant()) \
                 WITH CHECK (data_tenant_id = wyrd.current_tenant())",
                "cards",
            ),
            (
                "ALTER POLICY operator_access ON platform.tenants TO PUBLIC",
                "ALTER POLICY operator_access ON platform.tenants TO wyrd_platform",
                "tenants",
            ),
            (
                "CREATE POLICY widened ON wyrd.verification_queue USING (true)",
                "DROP POLICY widened ON wyrd.verification_queue",
                "verification_queue",
            ),
            (
                "GRANT TRUNCATE ON wyrd.cards TO wyrd_tenant",
                "REVOKE TRUNCATE ON wyrd.cards FROM wyrd_tenant",
                "holds TRUNCATE",
            ),
        ] {
            sqlx::query(AssertSqlSafe(break_sql))
                .execute(&superuser)
                .await
                .expect("superuser breaks tenant isolation");
            assert!(
                matches!(
                    fixture.wyrd_postgres().validate_schema().await,
                    Err(SqlError::SchemaNotReady { ref detail }) if detail.contains(refusal)
                ),
                "{break_sql}"
            );
            sqlx::query(AssertSqlSafe(restore_sql))
                .execute(&superuser)
                .await
                .expect("superuser restores tenant isolation");
        }

        sqlx::raw_sql(
            "CREATE TABLE iceberg_catalog.exposed_probe (id int); \
             GRANT SELECT ON iceberg_catalog.exposed_probe TO wyrd_tenant",
        )
        .execute(&superuser)
        .await
        .expect("superuser exposes a catalog table");
        assert!(matches!(
            fixture.vala_postgres().validate_schema(operator).await,
            Err(SqlError::SchemaNotReady { ref detail }) if detail.contains("iceberg_catalog")
        ));
        sqlx::query("DROP TABLE iceberg_catalog.exposed_probe")
            .execute(&superuser)
            .await
            .expect("superuser removes the exposed table");

        fixture
            .wyrd_postgres()
            .validate_schema()
            .await
            .expect("restored Wyrd schema validates");
        fixture
            .vala_postgres()
            .validate_schema(operator)
            .await
            .expect("restored Vala schema validates");
        let mut conn = fixture
            .wyrd_postgres()
            .tenant_conn(fixture.data_tenant_id())
            .await
            .expect("tenant transaction opens");
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM wyrd.cards")
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("tenant work runs after restore");
        drop(conn);
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM platform.tenants")
            .fetch_one(operator.pool())
            .await
            .expect("platform work runs after restore");

        sqlx::query(
            "UPDATE wyrd._sqlx_migrations SET checksum = '\\x00'::bytea \
             WHERE version = (SELECT max(version) FROM wyrd._sqlx_migrations)",
        )
        .execute(&superuser)
        .await
        .expect("superuser corrupts a Wyrd checksum");
        assert!(matches!(
            fixture.wyrd_postgres().validate_schema().await,
            Err(SqlError::MigrateChecksum { .. })
        ));

        sqlx::query(
            "DELETE FROM vala._sqlx_migrations \
             WHERE version = (SELECT max(version) FROM vala._sqlx_migrations)",
        )
        .execute(&superuser)
        .await
        .expect("superuser removes a Vala ledger row");
        assert!(matches!(
            fixture.vala_postgres().validate_schema(operator).await,
            Err(SqlError::SchemaNotReady { ref detail }) if detail.contains("is not applied")
        ));
    }

    /// Serving readiness refuses two-login deployments whose logins would
    /// defeat row-level security: a `BYPASSRLS` tenant login, a tenant login
    /// that is a member of the owner, and a platform login that does not own
    /// Wyrd's objects.
    #[tokio::test]
    async fn validate_schema_refuses_logins_that_defeat_row_security() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = fixture.superuser_pool().expect("superuser pool");
        let suffix = fixture.test_db.name.clone();
        let bypass = format!("bypass_{suffix}");
        let member = format!("member_{suffix}");
        for statement in [
            format!("CREATE ROLE {bypass} LOGIN BYPASSRLS PASSWORD 'probe'"),
            format!("CREATE ROLE {member} LOGIN PASSWORD 'probe' IN ROLE {PLATFORM_LOGIN}"),
        ] {
            sqlx::query(AssertSqlSafe(statement))
                .execute(&superuser)
                .await
                .expect("superuser creates a probe login");
        }

        let dsns = fixture.test_db.resolved_dsns().expect("serving DSNs");
        let platform = dsns.platform_login().clone();
        for (dsns, refusal) in [
            (
                ResolvedDsns {
                    app: login_as(&dsns.app, &bypass),
                    platform_admin: Some(platform.clone()),
                },
                "BYPASSRLS",
            ),
            (
                ResolvedDsns {
                    app: login_as(&dsns.app, &member),
                    platform_admin: Some(platform.clone()),
                },
                "owns",
            ),
            (
                ResolvedDsns {
                    app: dsns.app.clone(),
                    platform_admin: Some(dsns.app.clone()),
                },
                "does not own",
            ),
        ] {
            let wyrd = WyrdPostgres::connect_from_dsns(&dsns)
                .await
                .expect("probe pools build");
            assert!(
                matches!(
                    wyrd.validate_schema().await,
                    Err(SqlError::SchemaNotReady { ref detail }) if detail.contains(refusal)
                ),
                "{refusal} login passed readiness"
            );
            let vala = ValaPostgres::connect_from_dsns(&dsns)
                .await
                .expect("probe Vala pool builds");
            if refusal != "does not own" {
                assert!(matches!(
                    vala.validate_schema(fixture.operator_pool()).await,
                    Err(SqlError::SchemaNotReady { ref detail }) if detail.contains(refusal)
                ));
            }
        }

        for role in [&bypass, &member] {
            sqlx::query(AssertSqlSafe(format!("DROP ROLE {role}")))
                .execute(&superuser)
                .await
                .expect("superuser drops the probe login");
        }
        fixture
            .wyrd_postgres()
            .validate_schema()
            .await
            .expect("the two serving logins still validate");
    }

    /// With no platform URL, Wyrd and Vala readiness accept the one ordinary
    /// login that owns Wyrd's objects, and refuse a superuser and a login that
    /// does not own them.
    #[tokio::test]
    async fn validate_schema_shared_login_posture() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let superuser = database_dsn(&fixture.test_db.admin_dsn, &fixture.test_db.name)
            .expect("fixture superuser DSN rewrites");
        let dsns = fixture.test_db.resolved_dsns().expect("serving DSNs");
        for (login, refusal) in [
            (dsns.platform_login().clone(), None),
            (superuser, Some("superuser")),
            (dsns.app.clone(), Some("does not own")),
        ] {
            let dsns = ResolvedDsns {
                app: login,
                platform_admin: None,
            };
            let wyrd = WyrdPostgres::connect_from_dsns(&dsns)
                .await
                .expect("shared-login pools build");
            let result = wyrd.validate_schema().await;
            match refusal {
                None => {
                    result.expect("the owning login serves alone");
                    let vala = ValaPostgres::connect_from_dsns(&dsns)
                        .await
                        .expect("shared-login Vala pool builds");
                    let operator = wyrd.operator_pool().expect("platform pool exists");
                    vala.validate_schema(&operator)
                        .await
                        .expect("the owning login serves Vala alone");
                }
                Some(refusal) => assert!(
                    matches!(
                        result,
                        Err(SqlError::SchemaNotReady { ref detail }) if detail.contains(refusal)
                    ),
                    "accepted a shared {refusal} login"
                ),
            }
        }
    }

    /// Rewrites a serving DSN to log in as `role` with the probe password.
    fn login_as(dsn: &SecretString, role: &str) -> SecretString {
        let mut url = url::Url::parse(dsn.expose_secret()).expect("serving DSN parses");
        url.set_username(role).expect("DSN accepts a username");
        url.set_password(Some("probe"))
            .expect("DSN accepts a password");
        SecretString::from(url.to_string())
    }

    #[tokio::test]
    async fn start_with_slug_uses_custom_slug() {
        let fixture = PgFixture::start_with_slug("custom-tenant")
            .await
            .expect("fixture starts with custom slug");

        assert_eq!(fixture.tenant_slug(), "custom-tenant");
        assert_seeded_tenant(&fixture, "custom-tenant").await;
    }

    /// Repeated superuser probes reuse one fixture pool without exhausting
    /// the isolated Postgres server's connection budget.
    #[tokio::test]
    async fn assertion_pool_supports_repeated_fixture_probes() {
        let fixture = PgFixture::start().await.expect("fixture starts");

        for expected in 0_i32..32 {
            let assertion_pool = fixture.superuser_pool().expect("assertion pool clone");
            let (current_user, bypasses_rls, observed): (String, bool, i32) = sqlx::query_as(
                "SELECT current_user, rolbypassrls, $1::integer FROM pg_roles WHERE rolname = current_user",
            )
            .bind(expected)
            .fetch_one(&assertion_pool)
            .await
            .expect("table-owner assertion probe");

            assert_eq!(current_user, "wyrd_test_admin");
            assert!(bypasses_rls);
            assert_eq!(observed, expected);
            drop(assertion_pool);
        }
    }

    /// SQLx pool clones share lifecycle state, proving assertion callers must
    /// drop clones instead of explicitly closing them.
    #[tokio::test]
    async fn assertion_pool_clone_close_is_shared() {
        let fixture = PgFixture::start().await.expect("fixture starts");
        let first = fixture
            .superuser_pool()
            .expect("first assertion pool clone");
        let second = fixture
            .superuser_pool()
            .expect("second assertion pool clone");

        let (current_user, bypasses_rls): (String, bool) = sqlx::query_as(
            "SELECT current_user, rolbypassrls FROM pg_roles WHERE rolname = current_user",
        )
        .fetch_one(&first)
        .await
        .expect("first clone performs table-owner assertion");
        assert_eq!(current_user, "wyrd_test_admin");
        assert!(bypasses_rls);
        let observed: i32 = sqlx::query_scalar("SELECT 1")
            .fetch_one(&second)
            .await
            .expect("second clone performs assertion");
        assert_eq!(observed, 1);

        first.close().await;
        assert!(second.is_closed());
    }

    async fn assert_required_schemas(fixture: &PgFixture) {
        for schema in ["platform", "wyrd", "vala"] {
            let exists: (bool,) =
                sqlx::query_as("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)")
                    .bind(schema)
                    .fetch_one(fixture.operator_pool().pool())
                    .await
                    .expect("schema query succeeds");
            assert!(exists.0, "{schema} schema exists");
        }
    }

    async fn assert_single_tenant(fixture: &PgFixture) {
        // vala_sql's olap_minimal migration seeds the reserved system-owner
        // system tenant, so the fixture's own seeded tenant is the
        // only non-system row.
        let count: (i64,) =
            sqlx::query_as("SELECT count(*) FROM platform.tenants WHERE data_tenant_id <> $1")
                .bind(DataTenantId::SYSTEM_OWNER.as_uuid())
                .fetch_one(fixture.operator_pool().pool())
                .await
                .expect("tenant count query succeeds");

        assert_eq!(count.0, 1);
    }

    async fn assert_seeded_tenant(fixture: &PgFixture, expected_slug: &str) {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT slug
             FROM platform.tenants
             WHERE data_tenant_id = $1",
        )
        .bind(fixture.data_tenant_id().as_uuid())
        .fetch_all(fixture.operator_pool().pool())
        .await
        .expect("tenant query succeeds");

        assert_eq!(rows, vec![(expected_slug.to_owned(),)]);
    }

    async fn assert_current_tenant_bound(fixture: &PgFixture) {
        let mut conn = fixture.tenant_conn().await.expect("tenant conn opens");
        let current: (String,) = sqlx::query_as("SELECT current_setting($1)")
            .bind(CURRENT_TENANT_GUC)
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("current tenant setting is readable");

        assert_eq!(current.0, fixture.data_tenant_id().to_string());
        conn.commit().await.expect("tenant conn commits");
    }

    async fn assert_bare_app_pool_fails_loudly(fixture: &PgFixture) {
        let err = sqlx::query("SELECT count(*) FROM wyrd.auth_users")
            .execute(fixture.app_pool())
            .await
            .expect_err("bare app pool must fail without tenant binding");
        let msg = err.to_string();

        assert!(
            msg.contains("invalid input syntax for type uuid")
                || msg.contains("unrecognized configuration parameter"),
            "expected loud RLS failure, got: {err}"
        );
    }
}
