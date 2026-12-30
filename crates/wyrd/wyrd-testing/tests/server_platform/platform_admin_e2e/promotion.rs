//! Promotion of an earlier release's database through the shipped binary.

use std::net::SocketAddr;
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use secrecy::ExposeSecret as _;
use serde_json::Value;
use sqlx::PgPool;
use wyrd_spec::DataTenantId;
use wyrd_testing::{UnmigratedDatabase, built_wyrd_server_bin, reserve_loopback_addr};

/// The newest migration of the release before versioned bindings.
const EARLIER_RELEASE: i64 = 20_261_202_100_000;

/// How long the serving process may take to become ready.
const READY: Duration = Duration::from_secs(60);

/// An earlier release's database, and the environment one deployment of this
/// release runs against it.
struct Deployment {
    /// The database both releases use.
    database: UnmigratedDatabase,
    /// The tenant whose state the earlier release stored.
    tenant: DataTenantId,
    /// Working directory, store and Bifrost data of the serving process.
    home: tempfile::TempDir,
    /// The HTTP, gRPC and Bifrost peer sockets the serving process binds.
    listeners: [SocketAddr; 3],
}

/// The serving process, killed and reaped when a test ends early.
struct Serving(Child);

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Deployment {
    /// Migrate a fresh database through [`EARLIER_RELEASE`] and store one
    /// tenant's supported state in it.
    ///
    /// # Panics
    /// Panics when the database, migration, seed or a socket is unavailable.
    async fn earlier_release() -> Self {
        let database = UnmigratedDatabase::create()
            .await
            .expect("empty database creates");
        let pool = database.migrator_pool();
        let mut conn = pool.acquire().await.expect("migrator connects");
        sqlx::raw_sql(
            "CREATE SCHEMA IF NOT EXISTS platform; CREATE SCHEMA IF NOT EXISTS wyrd; \
             SET search_path TO wyrd, platform, public",
        )
        .execute(&mut *conn)
        .await
        .expect("migration bootstrap runs");
        wyrd_sql::MIGRATOR
            .run_to(EARLIER_RELEASE, &mut *conn)
            .await
            .expect("the earlier release's schema applies");
        conn.close().await.expect("bootstrap connection closes");

        let tenant = DataTenantId::new_v7();
        sqlx::query(
            "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status) \
             VALUES ($1, 'promoted', 'Promoted', 'active')",
        )
        .bind(tenant.as_uuid())
        .execute(pool)
        .await
        .expect("tenant seeds");
        let state = include_str!("../../../../wyrd-sql/tests/fixtures/pre_versioned_bindings.sql")
            .replace(":tenant", &format!("'{}'", tenant.as_uuid()));
        sqlx::raw_sql(sqlx::AssertSqlSafe(state))
            .execute(pool)
            .await
            .expect("earlier-release state seeds");
        let home = tempfile::tempdir().expect("deployment directory");
        std::fs::create_dir(home.path().join("store")).expect("object store directory");
        Self {
            database,
            tenant,
            home,
            listeners: std::array::from_fn(|_| reserve_loopback_addr().expect("a free socket")),
        }
    }

    /// The database as the platform login.
    fn pool(&self) -> &PgPool {
        self.database.migrator_pool()
    }

    /// The shipped `wyrd-server` with this deployment's whole configuration.
    ///
    /// # Panics
    /// Panics when the binary is not built or the database URL is unavailable.
    fn server(&self) -> Command {
        let [http, grpc, peer] = self.listeners;
        let mut command = Command::new(built_wyrd_server_bin());
        command
            .current_dir(self.home.path())
            .stdin(Stdio::null())
            .env(
                "WYRD_DATABASE_URL",
                self.database.url().expect("database URL").expose_secret(),
            )
            .env_remove("WYRD_PLATFORM_DATABASE_URL")
            .env_remove("WYRD_CONFIG_PATH")
            .env("APP_ENV", "development")
            .env("WYRD_KMS_BACKEND", "memory")
            .env("WYRD_KMS_ACTIVE_KEY", "dev")
            .env("WYRD_PUBLIC_URL", format!("http://{http}"))
            .env("WYRD_SERVER_BIND", http.to_string())
            .env("WYRD_GRPC_BIND", grpc.to_string())
            .env("WYRD_BIFROST_PEER_BIND_ADDR", peer.to_string())
            .env("WYRD_METRICS_BIND", "127.0.0.1:0")
            .env(
                "WYRD_STORAGE_URL",
                format!("file://{}", self.home.path().join("store").display()),
            )
            .env("WYRD_BIFROST_DATA_DIR", self.home.path().join("bifrost"));
        command
    }

    /// Run the shipped `wyrd-server migrate` to completion.
    ///
    /// # Panics
    /// Panics when the binary cannot run.
    fn migrate(&self) -> Output {
        self.server().arg("migrate").output().expect("migrate runs")
    }

    /// Everything the upgrade must keep: selected versions, bindings, roles,
    /// tenant grants and keys, without the columns the upgrade adds.
    ///
    /// # Panics
    /// Panics when a read fails.
    async fn retained(&self) -> Vec<Value> {
        sqlx::query_scalar(
            "SELECT body FROM (
                 SELECT 1 AS n, card_uid AS id, to_jsonb(c) AS body FROM wyrd.cards c
                 UNION ALL SELECT 2, binding_id, to_jsonb(b) - '{last_execution_id,
                        last_execution_at, last_execution_card_uid}'::text[]
                   FROM wyrd.verification_bindings b
                 UNION ALL SELECT 3, id, to_jsonb(o) FROM wyrd.auth_roles o WHERE NOT builtin
                 UNION ALL SELECT 4, id, to_jsonb(g) FROM wyrd.auth_role_bindings g
                 UNION ALL SELECT 5, id, to_jsonb(k) FROM wyrd.auth_api_keys k
             ) r ORDER BY n, id",
        )
        .fetch_all(self.pool())
        .await
        .expect("retained state reads")
    }

    /// What the serving binary has logged, for a failure message.
    fn log(&self) -> String {
        std::fs::read_to_string(self.home.path().join("server.log")).unwrap_or_default()
    }

    /// Read `path` under the tenant's API as `token`.
    ///
    /// # Panics
    /// Panics when the request fails, is refused, or answers no JSON.
    async fn read(&self, token: &str, path: &str) -> Value {
        let response = reqwest::Client::new()
            .get(format!(
                "http://{}/v1/tenants/promoted/{path}",
                self.listeners[0]
            ))
            .header("X-Wyrd-Access-Token", format!("Bearer {token}"))
            .send()
            .await
            .expect("the server answers");
        let status = response.status();
        let body = response.text().await.expect("the answer reads");
        assert!(
            status.is_success(),
            "{path}: {status} {body}\n{}",
            self.log()
        );
        serde_json::from_str(&body).expect("the answer is JSON")
    }

    /// Exchange the API key the earlier release issued for an access token.
    ///
    /// # Panics
    /// Panics when the exchange fails or is refused.
    async fn exchange_earlier_key(&self) -> String {
        let key = format!("wyrd_sk_{}_history_auditor", self.tenant.as_uuid().simple());
        let response = reqwest::Client::new()
            .post(format!("http://{}/auth/token", self.listeners[0]))
            .form(&[
                (
                    "grant_type",
                    "urn:ietf:params:oauth:grant-type:token-exchange",
                ),
                ("subject_token", key.as_str()),
                ("subject_token_type", "urn:wyrd:oauth:token-type:api_key"),
            ])
            .send()
            .await
            .expect("the server answers");
        let status = response.status();
        let body: Value = response.json().await.expect("the answer is JSON");
        assert!(status.is_success(), "{status}: {body}\n{}", self.log());
        body["access_token"]
            .as_str()
            .expect("an access token")
            .to_owned()
    }
}

/// Promoting an earlier release refuses a tenant that still depends on a
/// retired Card kind: `migrate` names the object, the serving binary will not
/// boot on the database, and no grant or selected version moves. It also
/// refuses a populated execution queue, clearing nothing. Once the retired
/// Card is gone and the queue is empty the same binary upgrades, serves, still
/// holds every one of them, and lets the key that release issued list both
/// Card versions and read the binding.
///
/// # Panics
/// Panics when a retired object is upgraded or served, a refusal changes
/// state, or the accepted upgrade does not become ready with that state whole.
#[tokio::test]
async fn an_upgrade_refuses_retired_state_before_serving_and_keeps_the_rest() {
    let deployment = Deployment::earlier_release().await;
    let supported = deployment.retained().await;
    sqlx::query(
        "INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, spec_hash, \
                                 status, sub_principal_id, act_principal_id) \
         SELECT '00000000-0000-7000-8000-000000000099', data_tenant_id, 'Trigger', 'nightly', \
                '1.0.0', '{}', 'h', 'active', card_uid, card_uid \
           FROM wyrd.cards WHERE card_uid = '00000000-0000-7000-8000-000000000001'",
    )
    .execute(deployment.pool())
    .await
    .expect("retired Card seeds");
    let retired = deployment.retained().await;

    let refused = deployment.migrate();
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "retired state upgraded");
    assert!(
        stderr.contains("Card Trigger/nightly@1.0.0 is a retired kind"),
        "{stderr}"
    );
    let boot = deployment.server().output().expect("the server runs");
    let stderr = String::from_utf8_lossy(&boot.stderr);
    assert!(!boot.status.success(), "served an unpromoted database");
    assert!(stderr.contains("WYRD_SQL_503_SCHEMA_NOT_READY"), "{stderr}");
    assert_eq!(deployment.retained().await, retired, "a refusal is inert");

    sqlx::query("DELETE FROM wyrd.cards WHERE kind = 'Trigger'")
        .execute(deployment.pool())
        .await
        .expect("retired Card is removed");
    let populated = deployment.migrate();
    let stderr = String::from_utf8_lossy(&populated.stderr);
    assert!(!populated.status.success(), "a populated queue upgraded");
    assert!(stderr.contains("admission_at"), "{stderr}");
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM wyrd.verifier_executions")
        .fetch_one(deployment.pool())
        .await
        .expect("the earlier queue is still installed");
    assert_eq!(kept, 2, "a refusal clears no execution");
    sqlx::raw_sql("DELETE FROM wyrd.operator_dispatches; DELETE FROM wyrd.verifier_executions;")
        .execute(deployment.pool())
        .await
        .expect("an administrator empties the queue");

    let migrated = deployment.migrate();
    assert!(
        migrated.status.success(),
        "{}",
        String::from_utf8_lossy(&migrated.stderr)
    );
    let log = deployment.home.path().join("server.log");
    let output = std::fs::File::create(&log).expect("server log opens");
    let mut serving = Serving(
        deployment
            .server()
            .stdout(output.try_clone().expect("log clones"))
            .stderr(output)
            .spawn()
            .expect("the server starts"),
    );
    let ready = format!("http://{}/readyz", deployment.listeners[0]);
    let deadline = tokio::time::Instant::now() + READY;
    while !reqwest::get(&ready)
        .await
        .is_ok_and(|response| response.status().is_success())
    {
        let exited = serving.0.try_wait().expect("the server is observed");
        assert!(
            exited.is_none() && tokio::time::Instant::now() < deadline,
            "never ready ({exited:?}): {}",
            deployment.log()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        deployment.retained().await,
        supported,
        "bindings, grants, keys and selected versions survive the upgrade and a boot"
    );

    let token = deployment.exchange_earlier_key().await;
    let versions = deployment
        .read(&token, "cards/Agent/support/versions")
        .await;
    assert_eq!(
        versions["versions"],
        serde_json::json!(["2.0.0", "1.0.0"]),
        "both Card versions stay listed: {versions}"
    );
    let binding = deployment
        .read(
            &token,
            "verification/bindings/00000000-0000-7000-8000-000000000011",
        )
        .await;
    assert_eq!(
        binding["binding_id"], "00000000-0000-7000-8000-000000000011",
        "the earlier release's binding stays readable under its key: {binding}"
    );
}
