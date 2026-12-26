//! Deleting a workspace through the real server: who can ask and how, what
//! stops at once, what undoing brings back, when removal may start and how it
//! proves itself, and what a deployment restored from an earlier backup does
//! before it serves anybody.

use std::path::Path;
use std::time::Duration;

use axum::http::header;
use secrecy::{ExposeSecret as _, SecretString};
use wyrd_spec::subscription::{AuthorityOutcome, DelinquencyStage};
use wyrd_testing::billing::BillingSimulator;
use wyrd_testing::principal::within_propagation;
use wyrd_testing::{StatementCapture, WyrdTestServerBuilder};

use super::super::contacts::relay_to_mailpit;
use super::super::mail_to;
use super::subscription::cycles::{age, billed_workspace, pay, reconciled, subscribe};
use super::subscription::nonpayment::unpaid_workspace;
use super::subscription::{quote, start, started, status as subscription};
use super::*;

/// The fixture workspace's key.
const FIXTURE: &str = "test-tenant-1";
/// Days the fixture deployment says its backups keep data.
const BACKUP_DAYS: u32 = 35;
/// The table every populated workspace holds rows in.
const TABLE: &str = "deletion_rows";
/// Longest a background step may take to show.
const DEADLINE: Duration = Duration::from_secs(60);

/// One workspace with an administrator, an API key, rows and an object.
struct Workspace {
    /// Its permanent id.
    id: DataTenantId,
    /// Its key.
    slug: String,
    /// Its administrator's password.
    password: SecretString,
    /// Its administrator's User id.
    admin: Uuid,
    /// A service key that reads its rows.
    key: SecretString,
}

/// Fills `slug` (tenant `id`) with an administrator, a service key, two rows
/// and one stored object.
///
/// # Panics
/// Panics when any of them is refused.
async fn populate(srv: &WyrdTestServer, id: DataTenantId, slug: &str) -> Workspace {
    let (admin, _, password) = srv
        .bootstrap_password_user_in_tenant(id, "owner", &["admin"])
        .await
        .expect("administrator seeds");
    let key = srv
        .bootstrap_service_in_tenant(id, "reader", &["admin"])
        .await
        .expect("service seeds")
        .api_key()
        .expect("a service carries a key")
        .clone();
    srv.create_bifrost_table_for_test(bifrost_oracle::catalog::CreateTableRequest {
        table: bifrost_oracle::catalog::TableRef::new(
            bifrost_oracle::namespaces::BifrostNamespace::Bifrost,
            TABLE,
        ),
        user_fields: vec![arrow::datatypes::Field::new(
            "value",
            arrow::datatypes::DataType::Int64,
            false,
        )],
        tenant: id,
        attribution: wyrd_spec::auth::Attribution::unresolved(),
        physical_layout: None,
    })
    .await
    .expect("table registers");
    srv.seed_bifrost_rows_for_tenant(id, &format!("bifrost.bifrost.{TABLE}"), &[40, 2])
        .await
        .expect("rows seed");
    store(srv, id, "kept.bin").await;
    Workspace {
        id,
        slug: slug.to_owned(),
        password,
        admin: admin.as_uuid(),
        key,
    }
}

/// Stores one object of `tenant` named `name`.
///
/// # Panics
/// Panics when storage refuses it.
async fn store(srv: &WyrdTestServer, tenant: DataTenantId, name: &str) {
    let card = Uuid::now_v7().to_string();
    let path = wyrd_storage::ValidatedPath {
        full: format!("{tenant}/cards/{card}/{name}"),
        data_tenant_id: tenant,
        card_uid: card,
        relative_path: name.to_owned(),
    };
    srv.state()
        .storage
        .put_object(
            &path,
            b"bytes".to_vec(),
            wyrd_spec::storage::ObjectDetail::default(),
        )
        .await
        .expect("object stores");
}

/// The Rust SDK's Bifrost client under `workspace`'s service key, or the
/// refusal's text.
async fn connected(
    srv: &WyrdTestServer,
    workspace: &Workspace,
) -> Result<wyrd_client::Bifrost, String> {
    use wyrd_client::transport::{GrpcConfig, HttpConfig};

    let client = wyrd_client::WyrdClient::with_config(wyrd_client::config::ClientConfig {
        http: HttpConfig {
            base_url: srv.base_url().expect("server is bound").to_owned(),
            ..HttpConfig::default()
        },
        grpc: GrpcConfig {
            endpoint: srv.grpc_url().expect("server is bound"),
            ..GrpcConfig::default()
        },
        credential: Some(workspace.key.clone()),
        ..Default::default()
    })
    .map_err(|error| error.to_string())?;
    wyrd_client::Bifrost::connect_with(&client, wyrd_client::bifrost::BifrostOptions::default())
        .await
        .map_err(|error| error.to_string())
}

/// The sum `workspace`'s service key reads from its rows through the Rust SDK,
/// or the refusal's text.
///
/// # Panics
/// Panics when an accepted answer is not one number.
async fn sum(srv: &WyrdTestServer, workspace: &Workspace) -> Result<i64, String> {
    use arrow::array::AsArray as _;

    let answer = connected(srv, workspace)
        .await?
        .sql(&sum_sql(), &[])
        .await
        .map_err(|error| error.to_string())?;
    Ok(answer.batches()[0]
        .column(0)
        .as_primitive::<arrow::datatypes::Int64Type>()
        .value(0))
}

/// Sums the rows [`populate`] seeds.
fn sum_sql() -> String {
    format!("SELECT sum(value) AS n FROM bifrost.bifrost.{TABLE}")
}

/// The status a query sent with an access token already issued answers.
///
/// # Panics
/// Panics when the route does not respond.
async fn query_status(srv: &WyrdTestServer, slug: &str, token: &str) -> StatusCode {
    let request = Request::post(format!("/v1/tenants/{slug}/query"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({ "sql": sum_sql() }).to_string()))
        .expect("request builds");
    srv.oneshot_authenticated(token, request)
        .await
        .expect("query responds")
        .status()
}

/// Signs `username` in to `slug` and returns the session cookie pair.
///
/// # Errors
/// Returns the refusal's text.
async fn sign_in(
    srv: &WyrdTestServer,
    slug: &str,
    username: &str,
    password: &SecretString,
) -> Result<String, String> {
    wyrd_testing::human_login::oneshot_password_cookie(
        srv,
        &srv.public_origin(),
        slug,
        username,
        password.expose_secret(),
    )
    .await
    .map_err(|error| error.to_string())
}

/// Sends one browser request with `cookie` and returns its status and body.
///
/// # Panics
/// Panics when the route does not respond with JSON.
async fn browse(
    srv: &WyrdTestServer,
    cookie: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::ORIGIN, srv.public_origin())
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .expect("request builds");
    let response = srv.oneshot(request).await.expect("route responds");
    (response.status(), body_json(response).await)
}

/// `slug`'s deletion route.
fn route(slug: &str) -> String {
    format!("/v1/tenants/{slug}/tenant/deletion")
}

/// Schedules `workspace`'s deletion as its freshly signed-in administrator,
/// naming it as the server does, and returns the accepted status.
///
/// # Panics
/// Panics when it is refused.
async fn schedule(srv: &WyrdTestServer, workspace: &Workspace) -> Value {
    let cookie = sign_in(srv, &workspace.slug, "owner", &workspace.password)
        .await
        .expect("administrator signs in");
    let uri = route(&workspace.slug);
    let (status, before) = browse(srv, &cookie, Method::GET, &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{before}");
    let confirmation = json!({
        "tenant_id": before["tenant_id"],
        "workspace_name": before["workspace_name"],
    });
    let (status, body) = browse(srv, &cookie, Method::POST, &uri, Some(confirmation)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body
}

/// Runs one statement over `tenant` past row security, as passing time does.
///
/// # Panics
/// Panics when Postgres refuses it.
async fn run(srv: &WyrdTestServer, tenant: DataTenantId, sql: &'static str) {
    let pool = srv.pg_fixture().superuser_pool().expect("superuser pool");
    let mut tx = pool.begin().await.expect("transaction opens");
    sqlx::query("SET LOCAL app.operator = 'on'")
        .execute(&mut *tx)
        .await
        .expect("operator session");
    sqlx::query(sql)
        .bind(tenant.as_uuid())
        .execute(&mut *tx)
        .await
        .expect("statement runs");
    tx.commit().await.expect("commits");
}

/// Ends `tenant`'s recovery.
///
/// # Panics
/// Panics when Postgres refuses it.
async fn end_recovery(srv: &WyrdTestServer, tenant: DataTenantId) {
    run(
        srv,
        tenant,
        "UPDATE platform.workspace_deletions
            SET recover_until = statement_timestamp() WHERE data_tenant_id = $1",
    )
    .await;
}

/// The operator's view of `tenant`'s deletion.
///
/// # Panics
/// Panics when the read is refused.
async fn operator_view(srv: &WyrdTestServer, session: &str, tenant: DataTenantId) -> Value {
    let uri = format!("/platform/tenants/{tenant}/deletion");
    let (status, body) = platform(srv, session, Method::GET, &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// Makes `tenant`'s deletion due and runs passes until `done` holds for the
/// operator's view, which it returns.
///
/// # Panics
/// Panics when it never does.
async fn passed(
    srv: &WyrdTestServer,
    session: &str,
    tenant: DataTenantId,
    done: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        run(
            srv,
            tenant,
            "UPDATE platform.workspace_deletions
                SET next_attempt_at = statement_timestamp() WHERE data_tenant_id = $1",
        )
        .await;
        let state = srv.state().platform_state();
        state.deletions.pass(state).await.expect("the pass runs");
        let seen = operator_view(srv, session, tenant).await;
        if done(&seen) {
            return seen;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the pass never got there: {seen}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// How many files `root` holds for `tenant`, less the accounting and audit
/// tables a removal keeps.
///
/// # Panics
/// Panics when a directory cannot be read.
fn stored_files(root: &Path, tenant: DataTenantId) -> usize {
    /// Counts the files under `dir`, skipping retained tables.
    fn count(dir: &Path) -> usize {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        entries
            .map(|entry| entry.expect("entry reads").path())
            .filter(|path| {
                ![
                    "system/usage_hourly",
                    "system/storage_hourly",
                    "system/audit_log",
                ]
                .iter()
                .any(|kept| path.ends_with(kept))
            })
            .map(|path| if path.is_dir() { count(&path) } else { 1 })
            .sum()
    }
    count(&root.join(tenant.to_string())) + count(&root.join(format!("tenants/{tenant}")))
}

/// Every table that still holds a row of `tenant`, across all three schemas.
///
/// # Panics
/// Panics when a table cannot be read.
async fn tables_with_rows(srv: &WyrdTestServer, tenant: DataTenantId) -> Vec<String> {
    let pool = srv.pg_fixture().superuser_pool().expect("superuser pool");
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_schema || '.' || table_name FROM information_schema.columns
          WHERE column_name = 'data_tenant_id' AND table_schema IN ('platform', 'wyrd', 'vala')
            AND (table_schema, table_name) IN (
                SELECT schemaname, tablename FROM pg_tables)
          ORDER BY 1",
    )
    .fetch_all(&pool)
    .await
    .expect("tables list");
    let mut held = Vec::new();
    for table in tables {
        let any: bool = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT EXISTS (SELECT 1 FROM {table} WHERE data_tenant_id = $1)"
        )))
        .bind(tenant.as_uuid())
        .fetch_one(&pool)
        .await
        .expect("table reads");
        if any {
            held.push(table);
        }
    }
    held
}

/// Asserts that object storage, Postgres and the catalog hold nothing of
/// `tenant` but accounting, audit and its deletion record.
///
/// # Panics
/// Panics when anything else is left or a store cannot be read.
async fn assert_emptied(srv: &WyrdTestServer, tenant: DataTenantId) {
    let root = srv.local_storage_root().expect("local storage");
    assert_eq!(stored_files(root, tenant), 0, "no object is left");
    let held = tables_with_rows(srv, tenant).await;
    let kept = [
        "platform.tenants",
        "platform.workspace_deletions",
        "platform.workspace_holds",
        "vala.",
        "wyrd.auth_authorization_revisions",
        "wyrd.subscription_",
        "wyrd.tenant_policies",
        "wyrd.usage_pricing_revisions",
    ];
    let surprising: Vec<_> = held
        .iter()
        .filter(|table| !kept.iter().any(|kept| table.starts_with(kept)))
        .collect();
    assert!(surprising.is_empty(), "rows survived in {surprising:?}");
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT fqn FROM vala.bifrost_tables WHERE data_tenant_id = $1
         UNION SELECT 'bifrost.' || split_part(table_namespace, '.', 4) || '.' || table_name
           FROM iceberg_catalog.iceberg_tables WHERE table_namespace LIKE '%' || $1::text || '%'
         ORDER BY 1",
    )
    .bind(tenant.as_uuid())
    .fetch_all(&srv.pg_fixture().superuser_pool().expect("superuser pool"))
    .await
    .expect("catalog reads");
    assert_eq!(
        tables,
        ["audit_log", "storage_hourly", "usage_hourly"].map(|t| format!("bifrost.system.{t}")),
        "only accounting and audit stay, until their own retention"
    );
}

/// A bound server that keeps decisions in `journal`.
fn journaling(journal: &Path) -> WyrdTestServerBuilder {
    WyrdTestServer::builder().with_deletion_journal_for_test(journal, BACKUP_DAYS)
}

/// Only an administrator who signed in within five minutes, naming the
/// workspace exactly, schedules its deletion; every other request changes
/// nothing. From the answer on, its keys, tokens, sessions and queries are
/// refused while another workspace works on, administrators are emailed as
/// soon as the deployment has a relay, paid
/// renewal is off, and only an administrator can look at the recovery. A
/// restart changes none of it. Undoing brings work back and leaves renewal off.
///
/// # Panics
/// Panics when a response, a message or a stored term differs from that.
#[tokio::test(flavor = "multi_thread")]
async fn an_administrator_schedules_and_undoes_a_deletion() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let journal = tempfile::tempdir().expect("journal directory");
    let srv = journaling(journal.path())
        .with_billing_for_test(&simulator)
        .start_bound()
        .await
        .expect("server starts");
    let session = operator(&srv).await;
    let id = srv.data_tenant_id();
    let subject = populate(&srv, id, FIXTURE).await;
    let other_id = srv
        .seed_tenant("deletion-other")
        .await
        .expect("tenant seeds");
    let other = populate(&srv, other_id, "deletion-other").await;
    let address = format!("owner-{}@example.com", subject.admin.simple());
    sqlx::query(
        "INSERT INTO wyrd.auth_user_contacts (data_tenant_id, user_id, address)
         VALUES ($1, $2, $3)",
    )
    .bind(id.as_uuid())
    .bind(subject.admin)
    .bind(&address)
    .execute(&srv.pg_fixture().superuser_pool().expect("superuser pool"))
    .await
    .expect("contact seeds");
    let (_, _, viewer) = srv
        .bootstrap_password_user_in_tenant(id, "watcher", &["viewer"])
        .await
        .expect("viewer seeds");
    let bearer = user(&srv, "deletion-bearer", &["admin"]).await;
    billed_workspace(&srv, &simulator, &bearer).await;
    let subscription = format!("/v1/tenants/{FIXTURE}/tenant/subscription");
    let (_, billed) = tenant(&srv, &bearer, Method::GET, &subscription, None).await;
    assert_eq!(billed["term"]["plan"]["name"], "individual", "{billed}");

    let viewer = sign_in(&srv, FIXTURE, "watcher", &viewer)
        .await
        .expect("signs in");
    let admin = sign_in(&srv, FIXTURE, "owner", &subject.password)
        .await
        .expect("signs in");
    let uri = route(FIXTURE);
    let (status, before) = browse(&srv, &admin, Method::GET, &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{before}");
    assert_eq!(before["deletion"], Value::Null);
    assert_eq!(before["emails_administrators"], false, "there is no relay");
    let exact = json!({ "tenant_id": id, "workspace_name": before["workspace_name"] });
    let post = |cookie: &str, body: &Value| {
        let (cookie, body, uri, srv) = (cookie.to_owned(), body.clone(), uri.clone(), &srv);
        async move { browse(srv, &cookie, Method::POST, &uri, Some(body)).await }
    };

    let (status, body) = tenant(&srv, &bearer, Method::POST, &uri, Some(exact.clone())).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "WYRD_AUTH_403_RECENT_LOGIN_REQUIRED")
    );
    let (status, body) = post(&viewer, &exact).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "WYRD_PERMISSION_403_DENIED_RBAC")
    );
    let mut wrong = exact.clone();
    wrong["workspace_name"] = json!("test-tenant-1 ");
    let (status, body) = post(&admin, &wrong).await;
    assert_eq!(
        (status, &body["details"]["field"]),
        (StatusCode::BAD_REQUEST, &json!("workspace_name"))
    );
    let mut wrong = exact.clone();
    wrong["tenant_id"] = json!(other_id);
    let (status, body) = post(&admin, &wrong).await;
    assert_eq!(
        (status, &body["details"]["field"]),
        (StatusCode::BAD_REQUEST, &json!("tenant_id"))
    );
    run(
        &srv,
        id,
        "UPDATE wyrd.auth_browser_sessions
            SET created_at = created_at - interval '6 minutes',
                expires_at = expires_at - interval '6 minutes'
          WHERE data_tenant_id = $1",
    )
    .await;
    let (status, body) = post(&admin, &exact).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "WYRD_AUTH_403_RECENT_LOGIN_REQUIRED")
    );
    assert_eq!(sum(&srv, &subject).await, Ok(42), "nothing changed yet");

    let live = srv.exchange_api_key(&subject.key).await.expect("exchanges");
    assert_eq!(query_status(&srv, FIXTURE, &live).await, StatusCode::OK);
    let scheduled = schedule(&srv, &subject).await;
    let recover_until = scheduled["deletion"]["recover_until"].clone();
    assert_eq!(scheduled["deletion"]["state"], "pending");
    assert_eq!(scheduled["deletion"]["recoverable"], true);
    assert!(
        srv.exchange_api_key(&subject.key).await.is_err(),
        "keys stop at once"
    );
    let refused = within_propagation(&StatusCode::UNAUTHORIZED, async || {
        query_status(&srv, FIXTURE, &live).await
    })
    .await;
    assert_eq!(refused, StatusCode::UNAUTHORIZED, "issued tokens stop");
    assert_eq!(
        sum(&srv, &other).await,
        Ok(42),
        "another workspace works on"
    );
    let (status, body) = browse(
        &srv,
        &admin,
        Method::GET,
        &format!("/v1/tenants/{FIXTURE}/tenant/policy"),
        None,
    )
    .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "WYRD_AUTH_403_WORKSPACE_DELETING")
    );
    let (status, listed) = browse(&srv, &admin, Method::GET, "/auth/browser/session", None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["sessions"][0]["deleting"], true, "{listed}");
    let (status, body) = browse(&srv, &viewer, Method::GET, &uri, None).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::FORBIDDEN, "WYRD_PERMISSION_403_DENIED_RBAC")
    );

    // Nobody could be told yet; they are once there is a relay.
    let seen = passed(&srv, &session, id, |_| true).await;
    assert_eq!(seen["deletion"]["state"], "pending");
    let api = relay_to_mailpit(&srv, &session).await;
    let (_, seen) = browse(&srv, &admin, Method::GET, &uri, None).await;
    assert_eq!(seen["emails_administrators"], true, "{seen}");
    for _ in 0..2 {
        passed(&srv, &session, id, |_| true).await;
    }
    let mail = mail_to(&api, &address).await;
    assert_eq!(mail.len(), 1, "told once: {mail:?}");
    assert!(
        mail[0].3.contains(&format!("/t/{FIXTURE}")),
        "{}",
        mail[0].3
    );

    let builder = journaling(journal.path()).with_billing_for_test(&simulator);
    let srv = srv.restart_bound(builder).await.expect("server restarts");
    let fresh = sign_in(&srv, FIXTURE, "owner", &subject.password)
        .await
        .expect("an administrator can still sign in");
    let (status, body) = browse(&srv, &fresh, Method::GET, &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["deletion"]["recover_until"], recover_until,
        "the clock never restarts"
    );
    assert!(sum(&srv, &subject).await.is_err(), "still fenced");

    let undo = format!("{uri}/restore");
    let (status, _) = browse(&srv, &viewer, Method::POST, &undo, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = browse(&srv, &fresh, Method::POST, &undo, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deletion"]["state"], "restored");
    let resumed = within_propagation(&Ok(42), async || sum(&srv, &subject).await).await;
    assert_eq!(resumed, Ok(42), "work resumes");
    let bearer = srv.exchange_api_key(&subject.key).await.expect("exchanges");
    let (status, after) = tenant(&srv, &bearer, Method::GET, &subscription, None).await;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert_eq!(after["term"]["starts_at"], billed["term"]["starts_at"]);
    assert_eq!(after["term"]["ends_at"], billed["term"]["ends_at"]);
    assert_eq!(
        after["term"]["usage"], billed["term"]["usage"],
        "use is kept"
    );
    assert_eq!(
        after["term"]["scheduled"]["plan"]["name"], "free",
        "{after}"
    );
    let (status, _) = browse(&srv, &fresh, Method::POST, &undo, None).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "there is nothing left to undo"
    );
    srv.shutdown().await.expect("server stops");
}

/// A deletion past its recovery waits for an operator's hold and names it.
/// Once released it removes the workspace from Postgres, the catalog and
/// object storage, and reports so only after a pass that found nothing: an
/// object written late is removed too. Backups are dated apart. Another
/// workspace keeps everything.
///
/// # Panics
/// Panics when a response differs or anything of the workspace is left.
#[tokio::test(flavor = "multi_thread")]
async fn a_removal_waits_for_holds_and_proves_every_store_is_empty() {
    let journal = tempfile::tempdir().expect("journal directory");
    let srv = journaling(journal.path())
        .start_bound()
        .await
        .expect("server starts");
    let session = operator(&srv).await;
    let mut both = Vec::new();
    for slug in ["deletion-gone", "deletion-stays"] {
        let id = srv.seed_tenant(slug).await.expect("tenant seeds");
        both.push(populate(&srv, id, slug).await);
    }
    let (gone, stays) = (&both[0], &both[1]);
    let root = srv.local_storage_root().expect("local storage").to_owned();
    assert!(
        stored_files(&root, gone.id) > 1,
        "rows and an object are stored"
    );

    let (status, body) = approve(&srv, &session, gone.id).await;
    assert_eq!(
        (status, &body["details"]["reason"]),
        (StatusCode::CONFLICT, &json!("billing_not_configured")),
        "nothing goes unpaid where nothing is sold: {body}"
    );

    let hold = format!("/platform/tenants/{}/holds/{}", gone.id, Uuid::now_v7());
    let dispute = Some(json!({ "reason": "payment dispute" }));
    for _ in 0..2 {
        let request = platform_request(Method::PUT, &hold, &session, dispute.clone());
        let placed = srv.oneshot(request).await.expect("route responds");
        assert_eq!(placed.status(), StatusCode::NO_CONTENT, "repeating is safe");
    }
    schedule(&srv, gone).await;
    end_recovery(&srv, gone.id).await;
    let seen = passed(&srv, &session, gone.id, |seen| {
        seen["blocked_by"] == json!(["hold"])
    })
    .await;
    assert_eq!(seen["deletion"]["state"], "pending");
    assert_eq!(seen["holds"].as_array().map(Vec::len), Some(1));
    let admin = sign_in(&srv, &gone.slug, "owner", &gone.password).await;
    let undo = format!("{}/restore", route(&gone.slug));
    let (status, body) = browse(&srv, &admin.expect("signs in"), Method::POST, &undo, None).await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "recovery ended, held or not: {body}"
    );
    assert!(stored_files(&root, gone.id) > 1, "a hold keeps the data");

    let request = platform_request(Method::DELETE, &hold, &session, None);
    let released = srv.oneshot(request).await.expect("route responds");
    assert_eq!(released.status(), StatusCode::NO_CONTENT);
    passed(&srv, &session, gone.id, |seen| {
        seen["deletion"]["state"] == "removing"
    })
    .await;
    store(&srv, gone.id, "late.bin").await;
    let seen = passed(&srv, &session, gone.id, |seen| {
        seen["deletion"]["state"] == "removed"
    })
    .await;

    assert_emptied(&srv, gone.id).await;
    let at = |field: &str| -> chrono::DateTime<chrono::Utc> {
        serde_json::from_value(seen["deletion"][field].clone()).expect("an instant")
    };
    assert_eq!(
        (at("copies_expire_at") - at("removed_at")).num_days(),
        i64::from(BACKUP_DAYS)
    );
    assert!(
        sign_in(&srv, &gone.slug, "owner", &gone.password)
            .await
            .is_err()
    );
    assert!(sum(&srv, gone).await.is_err());
    let request = platform_request(Method::PUT, &hold, &session, dispute);
    let late = srv.oneshot(request).await.expect("route responds");
    assert_eq!(
        late.status(),
        StatusCode::CONFLICT,
        "nothing is left to hold"
    );

    assert_eq!(
        sum(&srv, stays).await,
        Ok(42),
        "the other workspace is whole"
    );
    assert!(stored_files(&root, stays.id) > 1);
    srv.shutdown().await.expect("server stops");
}

/// Asks, as the operator behind `session`, to erase `tenant` after review.
///
/// # Panics
/// Panics when the route does not respond.
async fn approve(srv: &WyrdTestServer, session: &str, tenant: DataTenantId) -> (StatusCode, Value) {
    let uri = format!("/platform/tenants/{tenant}/deletion");
    platform(srv, session, Method::POST, &uri, None).await
}

/// Nonpayment alone never erases a workspace: at day 90 it waits for an
/// operator, whose approval is refused before review, while the billing
/// authority cannot say what was paid, for a workspace that a subscription paid
/// before day 90 reopens, and under a hold. Each refusal leaves the data and
/// starts nothing. Once unpaid and unheld, approval stops the workspace with
/// nothing to undo, and the ordinary removal empties every store without a
/// 30-day wait. Another workspace keeps everything.
///
/// # Panics
/// Panics when a response differs, anything is erased early, or anything of the
/// workspace is left.
#[tokio::test(flavor = "multi_thread")]
async fn an_operator_erases_an_unpaid_workspace_only_after_review() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let journal = tempfile::tempdir().expect("journal directory");
    let srv = journaling(journal.path())
        .with_billing_for_test(&simulator)
        .start_bound()
        .await
        .expect("server starts");
    let session = operator(&srv).await;
    let id = srv.data_tenant_id();
    let gone = populate(&srv, id, FIXTURE).await;
    let other = srv.seed_tenant("erasure-other").await.expect("seeds");
    let stays = populate(&srv, other, "erasure-other").await;
    let bearer = user(&srv, "erasure-bearer", &["admin"]).await;
    let root = srv.local_storage_root().expect("local storage").to_owned();
    let untouched = async |when: &str| {
        let state = srv.state().platform_state();
        state.deletions.pass(state).await.expect("the pass runs");
        let seen = operator_view(&srv, &session, id).await;
        assert_eq!(seen["deletion"], Value::Null, "{when}");
        assert!(stored_files(&root, id) > 1, "{when}");
    };

    subscribe(&srv, &simulator, &bearer, "individual").await;
    unpaid_workspace(&srv, &simulator, &bearer, DelinquencyStage::Closed).await;
    let (status, body) = approve(&srv, &session, id).await;
    assert_eq!(
        (status, &body["details"]["reason"]),
        (StatusCode::CONFLICT, &json!("not_in_review")),
        "closed is not review: {body}"
    );

    // A new subscription is paid just before day 90 while the authority is out.
    let closed = subscription(&srv, &bearer).await;
    let paid = started(start(&srv, &bearer, &quote(&closed, "team")).await);
    simulator.set_outage(true);
    simulator.confirm(paid);
    unpaid_workspace(&srv, &simulator, &bearer, DelinquencyStage::Review).await;
    let review = subscription(&srv, &bearer).await.delinquency;
    let review_at = review.expect("an unpaid renewal").review_at;
    simulator.tamper(paid, |record| {
        record.outcome = AuthorityOutcome::Confirmed {
            confirmed_at: review_at - chrono::TimeDelta::minutes(1),
        };
    });
    untouched("day 90 erases nothing").await;
    let (status, body) = approve(&srv, &session, id).await;
    assert_eq!(
        (status, &body["details"]["dependency"]),
        (StatusCode::SERVICE_UNAVAILABLE, &json!("billing")),
        "{body}"
    );
    untouched("an outage proves nothing").await;
    simulator.set_outage(false);
    let (status, body) = approve(&srv, &session, id).await;
    assert_eq!(
        (status, &body["details"]["reason"]),
        (StatusCode::CONFLICT, &json!("not_in_review")),
        "{body}"
    );
    untouched("the payment reopened it").await;
    let resumed = within_propagation(&Ok(42), async || sum(&srv, &gone).await).await;
    assert_eq!(resumed, Ok(42), "the payment reopened it");

    // What the first subscription still owed is its own reason to wait.
    simulator.collect();
    unpaid_workspace(&srv, &simulator, &bearer, DelinquencyStage::Review).await;
    // The closed period's invoice, for nothing, is issued and then settled.
    reconciled(&srv, &bearer, |_| true).await;
    let hold = format!("/platform/tenants/{id}/holds/{}", Uuid::now_v7());
    let dispute = Some(json!({ "reason": "payment dispute" }));
    let request = platform_request(Method::PUT, &hold, &session, dispute);
    let placed = srv.oneshot(request).await.expect("route responds");
    assert_eq!(placed.status(), StatusCode::NO_CONTENT);
    let (status, body) = approve(&srv, &session, id).await;
    assert_eq!(
        (status, &body["details"]["blocked_by"]),
        (StatusCode::CONFLICT, &json!(["hold"])),
        "{body}"
    );
    untouched("a hold keeps the data").await;
    let request = platform_request(Method::DELETE, &hold, &session, None);
    let released = srv.oneshot(request).await.expect("route responds");
    assert_eq!(released.status(), StatusCode::NO_CONTENT);
    untouched("releasing a hold approves nothing").await;

    let (status, body) = approve(&srv, &session, id).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["deletion"]["state"], "pending");
    assert_eq!(body["deletion"]["recover_until"], Value::Null);
    assert_eq!(body["deletion"]["recoverable"], false);
    assert!(srv.exchange_api_key(&gone.key).await.is_err(), "keys stop");
    let (status, body) = approve(&srv, &session, id).await;
    assert_eq!(status, StatusCode::CONFLICT, "approved once: {body}");

    // Only writes accepted before the fence are waited for.
    run(
        &srv,
        id,
        "UPDATE platform.workspace_deletions
            SET requested_at = requested_at - interval '16 minutes' WHERE data_tenant_id = $1",
    )
    .await;
    passed(&srv, &session, id, |seen| {
        seen["deletion"]["state"] == "removed"
    })
    .await;
    assert_emptied(&srv, id).await;
    assert!(sum(&srv, &gone).await.is_err());
    assert_eq!(
        sum(&srv, &stays).await,
        Ok(42),
        "the other workspace is whole"
    );
    assert!(stored_files(&root, stays.id) > 1);
    srv.shutdown().await.expect("server stops");
}

/// A payment the authority took after the approval, whose notice was lost, still
/// stops the erasure: removal starts only once the authority was asked again,
/// also when an earlier attempt was interrupted before it removed anything.
/// While the authority cannot answer nothing starts either. The approval is then
/// withdrawn for good: the workspace is back under review, its administrator
/// reads the subscription and nothing else, and the operator cannot approve
/// erasing a workspace that paid.
///
/// # Panics
/// Panics when anything is removed, or the workspace stays in deletion.
#[tokio::test(flavor = "multi_thread")]
async fn a_payment_after_approval_stops_the_erasure() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let journal = tempfile::tempdir().expect("journal directory");
    let srv = journaling(journal.path())
        .with_billing_for_test(&simulator)
        .start_bound()
        .await
        .expect("server starts");
    let session = operator(&srv).await;
    let id = srv.data_tenant_id();
    let subject = populate(&srv, id, FIXTURE).await;
    let root = srv.local_storage_root().expect("local storage").to_owned();
    let bearer = user(&srv, "late-payer", &["admin"]).await;
    subscribe(&srv, &simulator, &bearer, "individual").await;
    unpaid_workspace(&srv, &simulator, &bearer, DelinquencyStage::Review).await;
    // The closed period's invoice, for nothing, is issued and then settled.
    reconciled(&srv, &bearer, |_| true).await;
    let (status, body) = approve(&srv, &session, id).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    run(
        &srv,
        id,
        "UPDATE platform.workspace_deletions
            SET requested_at = requested_at - interval '16 minutes' WHERE data_tenant_id = $1",
    )
    .await;

    simulator.set_outage(true);
    let seen = passed(&srv, &session, id, |_| true).await;
    assert_eq!(seen["deletion"]["state"], "pending", "an outage: {seen}");

    // The authority said unpaid, then the first removal was interrupted.
    simulator.set_outage(false);
    let pool = srv.pg_fixture().superuser_pool().expect("superuser pool");
    sqlx::raw_sql(
        "CREATE FUNCTION public.interrupt() RETURNS trigger LANGUAGE plpgsql
             AS $$ BEGIN RAISE EXCEPTION 'interrupted'; END $$;
         CREATE TRIGGER interrupt BEFORE DELETE ON vala.bifrost_tables
             FOR EACH ROW EXECUTE FUNCTION public.interrupt();",
    )
    .execute(&pool)
    .await
    .expect("removal is interrupted");
    for _ in 0..2 {
        let seen = passed(&srv, &session, id, |_| true).await;
        assert_eq!(seen["deletion"]["state"], "pending", "not begun: {seen}");
    }
    sqlx::raw_sql("DROP TRIGGER interrupt ON vala.bifrost_tables;")
        .execute(&pool)
        .await
        .expect("removal can run again");

    simulator.collect();
    let seen = passed(&srv, &session, id, |seen| {
        seen["deletion"]["state"] != "pending"
    })
    .await;
    assert_eq!(seen["deletion"]["state"], "restored", "it was paid: {seen}");
    assert_eq!(seen["blocked_by"], json!([]), "{seen}");
    assert!(stored_files(&root, id) > 1, "the data is kept");
    let tables = tables_with_rows(&srv, id).await;
    assert!(
        tables
            .iter()
            .any(|table| table == "wyrd.auth_role_bindings"),
        "and everyone's access: {tables:?}"
    );

    let works = async || srv.exchange_api_key(&subject.key).await.is_ok();
    assert!(
        within_propagation(&true, works).await,
        "keys exchange again"
    );
    let admin = srv.exchange_api_key(&subject.key).await.expect("exchanges");
    let shut = within_propagation(&StatusCode::PAYMENT_REQUIRED, async || {
        query_status(&srv, FIXTURE, &admin).await
    })
    .await;
    assert_eq!(shut, StatusCode::PAYMENT_REQUIRED, "still under review");
    let review = subscription(&srv, &admin).await.delinquency;
    assert_eq!(
        review.map(|unpaid| unpaid.stage),
        Some(DelinquencyStage::Review)
    );
    let (status, body) = approve(&srv, &session, id).await;
    assert_eq!(status, StatusCode::CONFLICT, "it paid: {body}");
    srv.shutdown().await.expect("server stops");
}

/// A closed workspace's administrator who asks for its deletion on day 75 keeps
/// the whole recovery that began then: day 90 refers the unpaid subscription to
/// the operator, and the deletion can still be read and undone. Undone, the
/// workspace waits for that review, where a deletion that is over opens nothing.
///
/// # Panics
/// Panics when day 90 ends the recovery, or undoing it lifts the review.
#[tokio::test(flavor = "multi_thread")]
async fn a_review_does_not_shorten_a_deletions_recovery() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let journal = tempfile::tempdir().expect("journal directory");
    let srv = journaling(journal.path())
        .with_billing_for_test(&simulator)
        .start_bound()
        .await
        .expect("server starts");
    let id = srv.data_tenant_id();
    let subject = populate(&srv, id, FIXTURE).await;
    let bearer = user(&srv, "closed-admin", &["admin"]).await;
    subscribe(&srv, &simulator, &bearer, "individual").await;
    unpaid_workspace(&srv, &simulator, &bearer, DelinquencyStage::Closed).await;
    let day = chrono::TimeDelta::days(1);
    age(&srv, day * 45).await;
    schedule(&srv, &subject).await;
    age(&srv, day * 15 + chrono::TimeDelta::hours(1)).await;
    let state = srv.state();
    run(
        &srv,
        id,
        "UPDATE wyrd.subscription_cycles SET due_at = statement_timestamp()
          WHERE data_tenant_id = $1",
    )
    .await;
    wyrd_server_platform::reconcile_subscriptions(
        state.platform_state(),
        &state.subscription_meter(),
    )
    .await
    .expect("the pass runs");
    // This replica has learned of the review before anything is asked of it.
    let known = within_propagation(&Some(DelinquencyStage::Review), async || {
        let operator = srv.operator_pool();
        let budgets = state.tenant_policies.budgets(&operator, id);
        let budgets = budgets.await.expect("the policy reads");
        budgets.and_then(|budgets| budgets.delinquency)
    })
    .await;
    assert_eq!(known, Some(DelinquencyStage::Review));

    let admin = sign_in(&srv, FIXTURE, "owner", &subject.password)
        .await
        .expect("an administrator can still sign in");
    let uri = route(FIXTURE);
    let (status, body) = browse(&srv, &admin, Method::GET, &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deletion"]["recoverable"], true, "{body}");
    let undo = format!("{uri}/restore");
    let (status, body) = browse(&srv, &admin, Method::POST, &undo, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let shut = within_propagation(&StatusCode::PAYMENT_REQUIRED, async || {
        browse(&srv, &admin, Method::GET, &uri, None).await.0
    })
    .await;
    assert_eq!(
        shut,
        StatusCode::PAYMENT_REQUIRED,
        "only the review is left"
    );
    let review = subscription(&srv, &bearer).await.delinquency;
    assert_eq!(
        review.map(|unpaid| unpaid.stage),
        Some(DelinquencyStage::Review)
    );
    srv.shutdown().await.expect("server stops");
}

/// Copies every file under `from` into `to`.
///
/// # Panics
/// Panics when a file cannot be copied.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("directory is made");
    for entry in std::fs::read_dir(from).expect("directory reads") {
        let entry = entry.expect("entry reads");
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("file copies");
        }
    }
}

/// Every billing identity `tenant` has: its operations and references, and
/// each cycle's invoice, corrections and usage.
///
/// # Panics
/// Panics when they cannot be read.
async fn billing_identities(srv: &WyrdTestServer, tenant: DataTenantId) -> Value {
    sqlx::query_scalar(
        "SELECT jsonb_build_object(
            'operations', (SELECT jsonb_agg(jsonb_build_array(operation_id, request_id, state,
                                   provider_reference) ORDER BY operation_id)
                             FROM wyrd.subscription_operations WHERE data_tenant_id = $1),
            'cycles', (SELECT jsonb_agg(jsonb_build_array(starts_at, ends_at, segments, invoice,
                                   credits, undercharge, usage) ORDER BY starts_at)
                         FROM wyrd.subscription_cycles WHERE data_tenant_id = $1))",
    )
    .bind(tenant.as_uuid())
    .fetch_one(&srv.pg_fixture().superuser_pool().expect("superuser pool"))
    .await
    .expect("billing reads")
}

/// Every metered delivery the accounting table holds for `workspace`: its
/// identity, source, bytes, rows and objects, read by its own service key.
///
/// # Panics
/// Panics when the workspace is fenced or the rows cannot be read.
async fn deliveries(srv: &WyrdTestServer, workspace: &Workspace) -> Vec<String> {
    let sql = "SELECT delivery_id || ' ' || source || ' ' || CAST(accepted_at AS VARCHAR) || ' '
                      || CAST(bytes_delta AS VARCHAR) || ' ' || CAST(rows_delta AS VARCHAR) || ' '
                      || CAST(object_count_delta AS VARCHAR) AS delivery
                 FROM bifrost.system.usage_hourly ORDER BY delivery";
    let answer = connected(srv, workspace)
        .await
        .expect("connects")
        .sql(sql, &[])
        .await
        .expect("accounting rows read");
    answer
        .batches()
        .iter()
        .flat_map(|batch| {
            let column = arrow::compute::cast(batch.column(0), &arrow::datatypes::DataType::Utf8)
                .expect("text");
            arrow::array::AsArray::as_string::<i32>(&column)
                .iter()
                .map(|row| row.expect("no nulls").to_owned())
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The bytes the accounting table holds as accepted from each of `workspaces`
/// between `from` and `to`, read whether or not a workspace is fenced.
///
/// # Panics
/// Panics when the accounting cannot be read.
async fn metered(
    srv: &WyrdTestServer,
    workspaces: [&Workspace; 2],
    [from, to]: [chrono::DateTime<chrono::Utc>; 2],
) -> Vec<Vec<u64>> {
    let reports = wyrd_server_analytics::usage::service::UsageReports::new(srv.state().analytics());
    let mut bytes = Vec::new();
    for workspace in workspaces {
        let usage = reports
            .accepted_between(workspace.id, &[from, to])
            .await
            .expect("accounting reads");
        bytes.push(usage.accepted_bytes);
    }
    bytes
}

/// A deployment is restored, database, objects and server volume together, from a backup
/// taken while three populated workspaces were active. Since then one deletion
/// was scheduled and another finished, which only the journal still knows.
///
/// Before the restored server answers anything, both decisions hold again: the
/// scheduled workspace is fenced with its original deadline and can be undone,
/// the finished one is inaccessible although the backup brought its data back,
/// and that data is removed again. The third workspace reads its rows. Every
/// billing identity and metered byte is the one the backup held. A restored server that cannot
/// read the journal does not start.
///
/// # Panics
/// Panics when the restored deployment differs from that.
#[tokio::test(flavor = "multi_thread")]
async fn a_restored_backup_learns_every_later_deletion_before_it_serves() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let journal = tempfile::tempdir().expect("journal directory");
    let selling = || journaling(journal.path()).with_billing_for_test(&simulator);
    let srv = selling().start_bound().await.expect("server starts");
    let root_key = initialize_platform_root(&srv).await.expect("initializes");
    let pending = populate(&srv, srv.data_tenant_id(), FIXTURE).await;
    let bearer = srv.exchange_api_key(&pending.key).await.expect("exchanges");
    billed_workspace(&srv, &simulator, &bearer).await;
    let id = srv.seed_tenant("restore-gone").await.expect("tenant seeds");
    let gone = populate(&srv, id, "restore-gone").await;
    let id = srv
        .seed_tenant("restore-third")
        .await
        .expect("tenant seeds");
    let third = populate(&srv, id, "restore-third").await;
    for workspace in [&pending, &gone, &third] {
        assert_eq!(sum(&srv, workspace).await, Ok(42), "{}", workspace.slug);
    }
    srv.flush_bifrost().await.expect("writes land");

    // The rollback point, with nothing running over it.
    let billed = billing_identities(&srv, pending.id).await;
    let now = chrono::Utc::now();
    let range = [
        now - chrono::TimeDelta::days(60),
        now + chrono::TimeDelta::hours(1),
    ];
    let accepted = metered(&srv, [&pending, &third], range).await;
    assert!(
        accepted.iter().flatten().all(|bytes| *bytes > 0),
        "both workspaces were metered: {accepted:?}"
    );
    let (billed_rows, third_rows) = (
        deliveries(&srv, &pending).await,
        deliveries(&srv, &third).await,
    );
    assert!(!billed_rows.is_empty() && !third_rows.is_empty());
    let stopped = srv.stop_for_test(selling()).await.expect("server stops");
    let backup = stopped
        .pg_fixture()
        .back_up()
        .await
        .expect("database copies");
    let root = stopped
        .local_storage_root()
        .expect("local storage")
        .to_owned();
    let saved = tempfile::tempdir().expect("backup directory");
    copy_tree(&root, saved.path());
    let volume = tempfile::tempdir().expect("volume backup directory");
    copy_tree(stopped.volume(), volume.path());

    let srv = stopped.start_bound().await.expect("server starts again");
    let scheduled = schedule(&srv, &pending).await;
    schedule(&srv, &gone).await;
    end_recovery(&srv, gone.id).await;
    let session = platform_session(&srv, root_key.expose_secret()).await;
    passed(&srv, &session, gone.id, |seen| {
        seen["deletion"]["state"] == "removed"
    })
    .await;
    // The last decision is kept by the pass after the one that made it.
    passed(&srv, &session, gone.id, |_| true).await;
    assert_eq!(stored_files(&root, gone.id), 0);

    // Everything since the backup is lost but the journal.
    let stopped = srv.stop_for_test(selling()).await.expect("server stops");
    for entry in std::fs::read_dir(&root).expect("storage reads") {
        let path = entry.expect("entry reads").path();
        if path.is_dir() {
            std::fs::remove_dir_all(path).expect("directory empties");
        } else {
            std::fs::remove_file(path).expect("file is removed");
        }
    }
    copy_tree(saved.path(), &root);
    assert!(
        stored_files(&root, gone.id) > 1,
        "the restore brought its data back"
    );
    let status: String =
        sqlx::query_scalar("SELECT string_agg(DISTINCT status, ',') FROM platform.tenants")
            .fetch_one(&backup.superuser_pool().expect("superuser pool"))
            .await
            .expect("directory reads");
    assert_eq!(status, "active", "the backup knows of no deletion");
    let srv = stopped
        .restored_from(backup, volume.path().to_path_buf())
        .start_bound()
        .await
        .expect("the restored server starts");

    let refused = sign_in(&srv, &gone.slug, "owner", &gone.password).await;
    assert!(refused.is_err(), "the removed workspace never returns");
    assert!(sum(&srv, &gone).await.is_err());
    assert!(sum(&srv, &pending).await.is_err(), "the fence is back");
    assert_eq!(
        sum(&srv, &third).await,
        Ok(42),
        "the third workspace reads on"
    );
    let admin = sign_in(&srv, FIXTURE, "owner", &pending.password)
        .await
        .expect("an administrator can recover it");
    let (code, seen) = browse(&srv, &admin, Method::GET, &route(FIXTURE), None).await;
    assert_eq!(code, StatusCode::OK, "{seen}");
    assert_eq!(seen["deletion"], scheduled["deletion"], "deadline and all");

    let session = platform_session(&srv, root_key.expose_secret()).await;
    passed(&srv, &session, gone.id, |seen| {
        seen["deletion"]["state"] == "removed"
    })
    .await;
    assert_eq!(stored_files(&root, gone.id), 0, "its data is removed again");
    assert_eq!(billing_identities(&srv, pending.id).await, billed);
    assert_eq!(
        metered(&srv, [&pending, &third], range).await,
        accepted,
        "metering is neither lost nor counted twice"
    );
    assert_eq!(deliveries(&srv, &third).await, third_rows);

    let undo = format!("{}/restore", route(FIXTURE));
    let (code, body) = browse(&srv, &admin, Method::POST, &undo, None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let resumed = within_propagation(&Ok(42), async || sum(&srv, &pending).await).await;
    assert_eq!(resumed, Ok(42), "work resumes");
    assert_eq!(
        deliveries(&srv, &pending).await,
        billed_rows,
        "every delivery kept its identity and amounts"
    );
    let bearer = srv.exchange_api_key(&pending.key).await.expect("exchanges");
    let after = subscription(&srv, &bearer).await;
    let next = after.term.and_then(|term| term.scheduled);
    assert_eq!(
        next.map(|change| change.plan.name).as_deref(),
        Some("free"),
        "the replayed request stopped renewals again"
    );

    std::fs::write(
        journal
            .path()
            .join(format!("workspace-deletions/{}/zzz.json", third.id)),
        "not a decision",
    )
    .or_else(|_| {
        let dir = journal
            .path()
            .join(format!("workspace-deletions/{}", third.id));
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("zzz.json"), "not a decision")
    })
    .expect("journal is damaged");
    assert!(
        srv.restart_bound(selling()).await.is_err(),
        "a journal that cannot be read stops the start"
    );
}

/// Makes the journal under `journal` refuse writes until [`mend`], keeping
/// what it holds.
///
/// # Panics
/// Panics when its directory cannot be moved.
fn break_journal(journal: &Path) {
    let entries = journal.join("workspace-deletions");
    if entries.exists() {
        std::fs::rename(&entries, journal.join("aside")).expect("entries move aside");
    }
    std::fs::write(&entries, "in the way").expect("a file takes their place");
}

/// Undoes [`break_journal`].
///
/// # Panics
/// Panics when the directory cannot be put back.
fn mend(journal: &Path) {
    let entries = journal.join("workspace-deletions");
    std::fs::remove_file(&entries).expect("the file goes");
    if journal.join("aside").exists() {
        std::fs::rename(journal.join("aside"), &entries).expect("entries return");
    }
}

/// While the journal cannot be written, neither a deletion nor an undo is
/// confirmed, to the request or to a later read, although each took effect.
/// Once the journal is back the background pass records it, reads confirm it,
/// and a database restored from before it learns it: a confirmed deletion is
/// fenced again, and a confirmed undo is not reversed.
///
/// # Panics
/// Panics when an unrecorded decision is confirmed or a confirmed one is lost.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_recorded_decision_is_confirmed_and_survives_a_restore() {
    let journal = tempfile::tempdir().expect("journal directory");
    let builder = || journaling(journal.path());
    let srv = builder().start_bound().await.expect("server starts");
    let root_key = initialize_platform_root(&srv).await.expect("initializes");
    let subject = populate(&srv, srv.data_tenant_id(), FIXTURE).await;
    let uri = route(FIXTURE);
    let undo = format!("{uri}/restore");
    let mut serving = srv;
    // Each restored server runs on its copy until the end.
    let mut volumes = Vec::new();
    for (path, state) in [(&uri, "pending"), (&undo, "restored")] {
        let stopped = serving
            .stop_for_test(builder())
            .await
            .expect("server stops");
        let before = stopped.pg_fixture().back_up().await.expect("copies");
        let volume = tempfile::tempdir().expect("volume directory");
        copy_tree(stopped.volume(), volume.path());
        let srv = stopped.start_bound().await.expect("server starts");
        let admin = sign_in(&srv, FIXTURE, "owner", &subject.password)
            .await
            .expect("signs in");
        let (_, seen) = browse(&srv, &admin, Method::GET, &uri, None).await;
        let exact =
            json!({ "tenant_id": seen["tenant_id"], "workspace_name": seen["workspace_name"] });

        break_journal(journal.path());
        for (method, path) in [(Method::POST, path), (Method::GET, &uri)] {
            let body = (method == Method::POST).then(|| exact.clone());
            let (status, body) = browse(&srv, &admin, method, path, body).await;
            assert_eq!(
                (status, &body["details"]["reason"]),
                (StatusCode::SERVICE_UNAVAILABLE, &json!("not_recorded")),
                "{state}: {body}"
            );
        }
        mend(journal.path());
        let session = platform_session(&srv, root_key.expose_secret()).await;
        passed(&srv, &session, subject.id, |seen| {
            seen["deletion"]["state"] == state
        })
        .await;
        let (status, confirmed) = browse(&srv, &admin, Method::GET, &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{confirmed}");

        let stopped = srv.stop_for_test(builder()).await.expect("server stops");
        serving = stopped
            .restored_from(before, volume.path().to_path_buf())
            .start_bound()
            .await
            .expect("the restored server starts");
        let admin = sign_in(&serving, FIXTURE, "owner", &subject.password)
            .await
            .expect("signs in");
        let (_, kept) = browse(&serving, &admin, Method::GET, &uri, None).await;
        assert_eq!(kept["deletion"], confirmed["deletion"], "{state}");
        assert_eq!(
            sum(&serving, &subject).await.is_ok(),
            state == "restored",
            "{state}"
        );
        volumes.push(volume);
    }
    serving.shutdown().await.expect("server stops");
}

/// A hold released while a removal is about to start, when the journal cannot
/// take the release, removes nothing: a restore could bring the hold back after
/// its data was gone. Once the journal is back, the release is recorded and the
/// removal goes on.
///
/// # Panics
/// Panics when data goes before the release is recorded, or stays after it is.
#[tokio::test(flavor = "multi_thread")]
async fn an_unrecorded_release_lets_nothing_be_removed() {
    let journal = tempfile::tempdir().expect("journal directory");
    let srv = journaling(journal.path())
        .start_bound()
        .await
        .expect("server starts");
    let session = operator(&srv).await;
    let id = srv.data_tenant_id();
    let subject = populate(&srv, id, FIXTURE).await;
    let hold = format!("/platform/tenants/{id}/holds/{}", Uuid::now_v7());
    let dispute = Some(json!({ "reason": "payment dispute" }));
    let request = platform_request(Method::PUT, &hold, &session, dispute);
    let placed = srv.oneshot(request).await.expect("route responds");
    assert_eq!(placed.status(), StatusCode::NO_CONTENT);
    schedule(&srv, &subject).await;
    end_recovery(&srv, id).await;

    // Stops the pass after it checked the journal and before it reads the holds.
    let pool = srv.pg_fixture().superuser_pool().expect("superuser pool");
    let mut paused = pool.begin().await.expect("transaction opens");
    sqlx::query("SELECT 1 FROM wyrd.tenant_policies WHERE data_tenant_id = $1 FOR UPDATE")
        .bind(id.as_uuid())
        .execute(&mut *paused)
        .await
        .expect("the policy locks");
    let pausing: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *paused)
        .await
        .expect("backend reads");
    run(
        &srv,
        id,
        "UPDATE platform.workspace_deletions
            SET next_attempt_at = statement_timestamp() WHERE data_tenant_id = $1",
    )
    .await;
    let state = srv.state().platform_state();
    let released = async {
        let deadline = tokio::time::Instant::now() + DEADLINE;
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                  WHERE datname = current_database()
                    AND query LIKE 'SELECT 1 FROM wyrd.tenant_policies%FOR UPDATE'
                    AND $1 = ANY(pg_blocking_pids(pid)))",
            )
            .bind(pausing)
            .fetch_one(&pool)
            .await
            .expect("activity reads");
            if waiting {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "no pass waits");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        break_journal(journal.path());
        let (status, body) = platform(&srv, &session, Method::DELETE, &hold, None).await;
        assert_eq!(
            (status, &body["details"]["reason"]),
            (StatusCode::SERVICE_UNAVAILABLE, &json!("not_recorded")),
            "{body}"
        );
        paused.commit().await.expect("the pass goes on");
    };
    let (pass, ()) = tokio::join!(state.deletions.pass(state), released);
    pass.expect("the pass runs");
    let (row, _) = wyrd_sql::queries::workspace_deletions::deletion(&srv.operator_pool(), id)
        .await
        .expect("the deletion reads")
        .expect("a deletion exists");
    assert_eq!(row.removing_at, None, "nothing irreversible began");
    let tables = tables_with_rows(&srv, id).await;
    assert!(
        tables
            .iter()
            .any(|table| table == "wyrd.auth_role_bindings"),
        "{tables:?}"
    );

    mend(journal.path());
    passed(&srv, &session, id, |seen| {
        seen["deletion"]["removing_at"] != Value::Null
    })
    .await;
    srv.shutdown().await.expect("server stops");
}

/// A checkout opened before a deletion and paid only after the deletion was
/// undone buys its period and does not renew. A plan the administrator then
/// chooses does.
///
/// # Panics
/// Panics when the old checkout renews or the new choice does not.
#[tokio::test(flavor = "multi_thread")]
async fn a_checkout_from_before_a_deletion_never_restarts_renewals() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let journal = tempfile::tempdir().expect("journal directory");
    let srv = journaling(journal.path())
        .with_billing_for_test(&simulator)
        .start_bound()
        .await
        .expect("server starts");
    let subject = populate(&srv, srv.data_tenant_id(), FIXTURE).await;
    let bearer = srv.exchange_api_key(&subject.key).await.expect("exchanges");
    let quoted = subscription(&srv, &bearer).await;
    let old = started(start(&srv, &bearer, &quote(&quoted, "individual")).await);

    schedule(&srv, &subject).await;
    let admin = sign_in(&srv, FIXTURE, "owner", &subject.password)
        .await
        .expect("signs in");
    let undo = format!("{}/restore", route(FIXTURE));
    let (status, body) = browse(&srv, &admin, Method::POST, &undo, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    pay(&srv, &simulator, old).await;

    let works = async || srv.exchange_api_key(&subject.key).await.is_ok();
    assert!(
        within_propagation(&true, works).await,
        "the key works again"
    );
    let bearer = srv.exchange_api_key(&subject.key).await.expect("exchanges");
    let paid = subscription(&srv, &bearer).await;
    let term = paid.term.as_ref().expect("the period was bought");
    assert_eq!(term.plan.name, "individual");
    assert_eq!(
        term.scheduled.as_ref().map(|next| next.plan.name.as_str()),
        Some("free"),
        "it does not renew"
    );

    let change = term.scheduled.as_ref().expect("a change").schedule_id;
    let uri = format!("/v1/tenants/{FIXTURE}/tenant/subscription/scheduled/{change}");
    let request = Request::delete(uri).body(Body::empty()).expect("builds");
    let cleared = srv.oneshot_authenticated(&bearer, request).await;
    assert!(cleared.expect("responds").status().is_success());
    let paid = subscription(&srv, &bearer).await;
    let new = started(start(&srv, &bearer, &quote(&paid, "team")).await);
    pay(&srv, &simulator, new).await;
    let chosen = subscription(&srv, &bearer).await;
    let term = chosen.term.as_ref().expect("a period runs");
    assert_eq!(term.plan.name, "team");
    assert!(term.scheduled.is_none(), "a new choice renews: {term:?}");
    srv.shutdown().await.expect("server stops");
}

/// A plan bought after an undo still renews when a backup taken after the
/// purchase is restored and the journal holds a hold placed since. The hold is
/// back too.
///
/// # Panics
/// Panics when the restored server drops the hold or schedules another plan.
#[tokio::test(flavor = "multi_thread")]
async fn a_replayed_hold_leaves_a_plan_bought_after_the_undo_renewing() {
    let simulator = BillingSimulator::start().expect("simulator starts");
    let journal = tempfile::tempdir().expect("journal directory");
    let selling = || journaling(journal.path()).with_billing_for_test(&simulator);
    let srv = selling().start_bound().await.expect("server starts");
    let root_key = initialize_platform_root(&srv).await.expect("initializes");
    let subject = populate(&srv, srv.data_tenant_id(), FIXTURE).await;
    schedule(&srv, &subject).await;
    let admin = sign_in(&srv, FIXTURE, "owner", &subject.password)
        .await
        .expect("signs in");
    let undo = format!("{}/restore", route(FIXTURE));
    let (status, body) = browse(&srv, &admin, Method::POST, &undo, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let works = async || srv.exchange_api_key(&subject.key).await.is_ok();
    assert!(within_propagation(&true, works).await, "the key works");
    let bearer = srv.exchange_api_key(&subject.key).await.expect("exchanges");
    let quoted = subscription(&srv, &bearer).await;
    let team = started(start(&srv, &bearer, &quote(&quoted, "team")).await);
    pay(&srv, &simulator, team).await;

    let stopped = srv.stop_for_test(selling()).await.expect("server stops");
    let backup = stopped.pg_fixture().back_up().await.expect("copies");
    let volume = tempfile::tempdir().expect("volume directory");
    copy_tree(stopped.volume(), volume.path());
    let srv = stopped.start_bound().await.expect("server starts");
    let session = platform_session(&srv, root_key.expose_secret()).await;
    let hold = format!("/platform/tenants/{}/holds/{}", subject.id, Uuid::now_v7());
    let reason = Some(json!({ "reason": "payment dispute" }));
    let request = platform_request(Method::PUT, &hold, &session, reason);
    let placed = srv.oneshot(request).await.expect("route responds");
    assert_eq!(placed.status(), StatusCode::NO_CONTENT);

    let stopped = srv.stop_for_test(selling()).await.expect("server stops");
    let srv = stopped
        .restored_from(backup, volume.path().to_path_buf())
        .start_bound()
        .await
        .expect("the restored server starts");
    let session = platform_session(&srv, root_key.expose_secret()).await;
    let seen = operator_view(&srv, &session, subject.id).await;
    assert_eq!(seen["holds"].as_array().map(Vec::len), Some(1), "{seen}");
    let bearer = srv.exchange_api_key(&subject.key).await.expect("exchanges");
    let kept = subscription(&srv, &bearer).await;
    let term = kept.term.as_ref().expect("a period runs");
    assert_eq!(term.plan.name, "team");
    assert!(term.scheduled.is_none(), "it still renews: {term:?}");
    srv.shutdown().await.expect("server stops");
}

/// A deployment that keeps no deletion journal refuses to delete a workspace
/// and says what its operator must set, and the workspace works on. One whose
/// journal is its own storage does not start.
///
/// # Panics
/// Panics when a deletion is accepted or the server starts.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_deleted_without_a_separate_journal() {
    let srv = WyrdTestServer::start_bound().await.expect("server starts");
    let subject = populate(&srv, srv.data_tenant_id(), FIXTURE).await;
    let admin = sign_in(&srv, FIXTURE, "owner", &subject.password)
        .await
        .expect("signs in");
    let uri = route(FIXTURE);
    let (_, before) = browse(&srv, &admin, Method::GET, &uri, None).await;
    let exact = json!({ "tenant_id": subject.id, "workspace_name": before["workspace_name"] });
    let (status, body) = browse(&srv, &admin, Method::POST, &uri, Some(exact)).await;
    assert_eq!(
        (status, &body["details"]["reason"]),
        (
            StatusCode::CONFLICT,
            &json!("deletion_journal_not_configured")
        )
    );
    let (_, after) = browse(&srv, &admin, Method::GET, &uri, None).await;
    assert_eq!(after["deletion"], Value::Null);
    assert_eq!(sum(&srv, &subject).await, Ok(42), "the workspace works on");

    let own = srv.local_storage_root().expect("local storage").to_owned();
    assert!(
        srv.restart_bound(journaling(&own)).await.is_err(),
        "a journal inside the deployment's own storage stops the start"
    );
}

/// Reading a deletion costs the same statements with one hold and one
/// administrator as with fifty of each.
///
/// # Panics
/// Panics when a read fails or its statements grow.
#[tokio::test]
async fn deletion_reads_cost_fixed_statements() {
    let capture = StatementCapture::installed(&["read_deletion", "read_operator_deletion"]);
    let srv = WyrdTestServer::builder()
        .start_in_process()
        .await
        .expect("server starts");
    let session = operator(&srv).await;
    let admin = user(&srv, "deletion-reader", &["admin"]).await;
    let id = srv.data_tenant_id();
    let mut counts = Vec::new();
    for holds in [1, 50] {
        sqlx::query(
            "INSERT INTO platform.workspace_holds (data_tenant_id, hold_id, reason, placed_by, placed_at)
             SELECT $1, gen_random_uuid(), 'dispute', gen_random_uuid(), statement_timestamp()
               FROM generate_series((SELECT count(*) FROM platform.workspace_holds) + 1, $2)",
        )
        .bind(id.as_uuid())
        .bind(i64::from(holds))
        .execute(&srv.pg_fixture().superuser_pool().expect("superuser pool"))
        .await
        .expect("holds seed");
        capture.take();
        let (status, body) = tenant(&srv, &admin, Method::GET, &route(FIXTURE), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let own = capture.take().len();
        let seen = operator_view(&srv, &session, id).await;
        assert_eq!(
            seen["holds"].as_array().map(Vec::len),
            usize::try_from(holds).ok()
        );
        counts.push((own, capture.take().len()));
    }
    assert_eq!(counts[0], counts[1], "statements grow with holds");
    assert!(
        (1..=3).contains(&counts[0].0) && (1..=5).contains(&counts[0].1),
        "over budget, or not measured: {counts:?}"
    );
}
