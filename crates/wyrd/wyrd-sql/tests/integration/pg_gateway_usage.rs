//! Durable proof that Gateway quota usage and budget spend are counted once
//! across servers and across the drained cutover from the call-linked
//! reservation ledger.
//!
//! Each server persists absolute per-server rows through
//! `sync_gateway_usage`; every reader counts the other servers' committed
//! rows once, and only its own tenant's.

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::types::Json;
use uuid::Uuid;
use wyrd_dev_fixtures::pg::{PgFixture, UnmigratedDatabase};
use wyrd_spec::DataTenantId;
use wyrd_spec::gateway::{GatewayPolicySubject, GatewayPolicyTarget};
use wyrd_sql::queries::gateway_admission::{
    GatewayBudgetSpend, GatewayUsageConcurrency, GatewayUsageView, GatewayUsageWindow,
    GatewayUsageWrite, sync_gateway_usage,
};

/// The one limit key these proofs charge.
const KEY: &str = "k";

/// Version of the migration immediately before the spend-total migration.
const PRE_SPEND_VERSION: i64 = 20_261_126_020_000;

/// One `wyrd.gateway_usage_spend` row: tenant, subject, target, period
/// start and end, owning server, and spend as text.
type SpendRow = (
    Uuid,
    Value,
    Value,
    DateTime<Utc>,
    DateTime<Utc>,
    Uuid,
    String,
);

/// Version of the migration immediately before the batch projection.
const PRE_PROJECTION_VERSION: i64 = 20_261_126_040_000;

/// Start of the minute containing now.
///
/// # Panics
/// Never panics: a whole minute of the current time is a valid timestamp.
fn this_minute() -> DateTime<Utc> {
    let now = Utc::now().timestamp();
    DateTime::from_timestamp(now - now.rem_euclid(60), 0).expect("minute start is valid")
}

/// Today's one-day budget period, `[midnight, midnight + 1 day)`.
///
/// # Panics
/// Never panics: midnight of the current date is a valid time.
fn today() -> (DateTime<Utc>, DateTime<Utc>) {
    let start = Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .expect("midnight")
        .and_utc();
    (start, start + TimeDelta::days(1))
}

/// A tenant budget's spend `total` over every call in `period`.
fn spend(period: (DateTime<Utc>, DateTime<Utc>), total: &str) -> GatewayBudgetSpend {
    targeted(GatewayPolicyTarget::All, period, total)
}

/// A tenant budget's spend `total` over the calls `target` covers in
/// `period`.
fn targeted(
    target: GatewayPolicyTarget,
    (period_start, period_end): (DateTime<Utc>, DateTime<Utc>),
    total: &str,
) -> GatewayBudgetSpend {
    GatewayBudgetSpend {
        subject: Json(GatewayPolicySubject::Tenant),
        target: Json(target),
        period_start,
        period_end,
        spend: total.to_owned(),
    }
}

/// Persists `server`'s absolute `requests` and `tokens` in `window`, its
/// `running` calls under [`KEY`] lasting `lease_seconds`, and its `spend`
/// totals, returning the committed shared view.
///
/// # Panics
/// Panics when the tenant connection, the synchronization, or its commit
/// fails.
async fn sync(
    fixture: &PgFixture,
    tenant: DataTenantId,
    server: Uuid,
    window: DateTime<Utc>,
    (requests, tokens): (i64, i64),
    (running, lease_seconds): (i64, f64),
    spend: &[GatewayBudgetSpend],
) -> GatewayUsageView {
    let windows = [GatewayUsageWindow {
        limit_key: KEY.to_owned(),
        window_start: window,
        requests,
        tokens,
    }];
    let concurrency = [GatewayUsageConcurrency {
        limit_key: KEY.to_owned(),
        active: running,
    }];
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let view = sync_gateway_usage(
        &mut conn,
        &GatewayUsageWrite {
            server_id: server,
            windows: if requests > 0 { &windows } else { &[] },
            window_floor: window - TimeDelta::minutes(1),
            concurrency: if running > 0 { &concurrency } else { &[] },
            concurrency_lease_seconds: lease_seconds,
            spend,
            publish: true,
        },
    )
    .await
    .expect("usage synchronizes");
    conn.commit().await.expect("synchronization commits");
    view
}

/// The requests, tokens, and running calls `view` counts for [`KEY`].
fn counted(view: &GatewayUsageView, window: DateTime<Utc>) -> (i64, i64, i64) {
    let (requests, tokens) = view
        .windows
        .iter()
        .filter(|w| w.limit_key == KEY && w.window_start == window)
        .fold((0, 0), |(r, t), w| (r + w.requests, t + w.tokens));
    let running = view
        .concurrency
        .iter()
        .filter(|c| c.limit_key == KEY)
        .map(|c| c.active)
        .sum();
    (requests, tokens, running)
}

/// The spend totals of `rows`, as `(period_end, total)` pairs in order.
fn totals(rows: &[GatewayBudgetSpend]) -> Vec<(DateTime<Utc>, String)> {
    let mut totals: Vec<_> = rows
        .iter()
        .map(|row| (row.period_end, row.spend.clone()))
        .collect();
    totals.sort();
    totals
}

/// Two servers' window, concurrency, and spend totals are each counted once
/// by the other: a server's total replaces its own row, never adds to it or
/// overwrites another server's, may decrease when a hold settles lower, and
/// a server reads its own rows back separately; a read that does not
/// publish writes nothing; ended periods are pruned; neither reader counts
/// another tenant's usage.
///
/// # Panics
/// Panics when the fixture or a statement fails, or a reader counts usage
/// other than once.
#[tokio::test]
async fn gateway_cache_spend_server_totals() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let other = fixture
        .seed_additional_tenant("gateway-usage-other")
        .await
        .expect("other tenant seeds");
    let window = this_minute();
    let day = today();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());

    let view = sync(
        &fixture,
        tenant,
        a,
        window,
        (2, 7),
        (1, 30.0),
        &[spend(day, "0.006")],
    )
    .await;
    assert_eq!(counted(&view, window), (0, 0, 0), "a reads no other server");
    assert_eq!(totals(&view.own), [(day.1, "0.006".to_owned())]);
    let view = sync(
        &fixture,
        tenant,
        b,
        window,
        (1, 3),
        (1, 30.0),
        &[spend(day, "0.004")],
    )
    .await;
    assert_eq!(counted(&view, window), (2, 7, 1), "b counts a once");
    assert_eq!(totals(&view.spend), [(day.1, "0.006".to_owned())]);

    for _ in 0..2 {
        let view = sync(
            &fixture,
            tenant,
            a,
            window,
            (2, 7),
            (1, 30.0),
            &[spend(day, "0.006")],
        )
        .await;
        assert_eq!(counted(&view, window), (1, 3, 1), "a counts b once");
        assert_eq!(
            totals(&view.spend),
            [(day.1, "0.004".to_owned())],
            "a excludes its own spend and counts b's once"
        );
    }
    let view = sync(
        &fixture,
        tenant,
        b,
        window,
        (1, 3),
        (1, 30.0),
        &[spend(day, "0.004")],
    )
    .await;
    assert_eq!(
        totals(&view.spend),
        [(day.1, "0.006".to_owned())],
        "a replayed absolute total replaces, never adds"
    );

    sync(
        &fixture,
        tenant,
        a,
        window,
        (2, 7),
        (0, 30.0),
        &[spend(day, "0.002")],
    )
    .await;
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let view = sync_gateway_usage(
        &mut conn,
        &GatewayUsageWrite {
            server_id: a,
            windows: &[],
            window_floor: window - TimeDelta::minutes(1),
            concurrency: &[],
            concurrency_lease_seconds: 30.0,
            spend: &[spend(day, "0.009")],
            publish: false,
        },
    )
    .await
    .expect("read-only synchronization");
    conn.commit().await.expect("read commits");
    assert_eq!(
        totals(&view.own),
        [(day.1, "0.002".to_owned())],
        "a read writes nothing"
    );
    let ended = (day.0 - TimeDelta::days(1), day.0);
    let view = sync(
        &fixture,
        tenant,
        b,
        window,
        (1, 3),
        (1, 30.0),
        &[spend(ended, "1")],
    )
    .await;
    assert_eq!(
        totals(&view.spend),
        [(day.1, "0.002".to_owned())],
        "a lower settled total replaces the hold; an ended period is not counted"
    );
    assert_eq!(counted(&view, window), (2, 7, 0), "a's call ended");
    let mut conn = fixture.tenant_conn_for(tenant).await.expect("tenant conn");
    let ended_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wyrd.gateway_usage_spend WHERE period_end <= statement_timestamp()",
    )
    .fetch_one(&mut **conn.transaction())
    .await
    .expect("ended rows read");
    assert_eq!(ended_rows, 0, "ended periods are pruned");
    drop(conn);

    let view = sync(&fixture, other, b, window, (0, 0), (0, 30.0), &[]).await;
    assert_eq!(
        counted(&view, window),
        (0, 0, 0),
        "another tenant reads nothing"
    );
    assert!(
        view.spend.is_empty() && view.own.is_empty(),
        "another tenant reads no spend"
    );
}

/// Budgets sharing a subject and period but naming different targets keep
/// separate absolute totals: another server reads each target's spend
/// apart, and replacing one target's total leaves the other's unchanged.
///
/// # Panics
/// Panics when the fixture or a statement fails, or a target's spend is
/// read other than once and apart from the other.
#[tokio::test]
async fn gateway_budget_spend_targets_are_independent() {
    let fixture = PgFixture::start().await.expect("fixture starts");
    let tenant = fixture.data_tenant_id();
    let window = this_minute();
    let day = today();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let deployment = GatewayPolicyTarget::Deployment {
        deployment: wyrd_spec::ids::ProviderDeploymentName::new("dep-a").expect("deployment name"),
    };
    let by_target = |view: &GatewayUsageView| {
        let mut rows: Vec<_> = view
            .spend
            .iter()
            .map(|row| (row.target.0.clone(), row.spend.clone()))
            .collect();
        rows.sort_by_key(|(target, _)| serde_json::to_string(target).expect("target encodes"));
        rows
    };

    sync(
        &fixture,
        tenant,
        a,
        window,
        (0, 0),
        (0, 30.0),
        &[
            spend(day, "0.012"),
            targeted(deployment.clone(), day, "0.004"),
        ],
    )
    .await;
    let view = sync(&fixture, tenant, b, window, (0, 0), (0, 30.0), &[]).await;
    assert_eq!(
        by_target(&view),
        [
            (GatewayPolicyTarget::All, "0.012".to_owned()),
            (deployment.clone(), "0.004".to_owned()),
        ],
        "each target's spend is read apart"
    );

    sync(
        &fixture,
        tenant,
        a,
        window,
        (0, 0),
        (0, 30.0),
        &[targeted(deployment.clone(), day, "0.005")],
    )
    .await;
    let view = sync(&fixture, tenant, b, window, (0, 0), (0, 30.0), &[]).await;
    assert_eq!(
        by_target(&view),
        [
            (GatewayPolicyTarget::All, "0.012".to_owned()),
            (deployment, "0.005".to_owned()),
        ],
        "replacing one target's total leaves the other's"
    );
}

/// A fresh database migrated through `version` only, so a test can stage
/// previous-release data before the migrations after it run.
///
/// # Panics
/// Panics when the database cannot be created or migrated.
async fn migrated_to(version: i64) -> UnmigratedDatabase {
    let database = UnmigratedDatabase::create()
        .await
        .expect("empty database creates");
    let mut conn = database
        .migrator_pool()
        .acquire()
        .await
        .expect("migrator connects");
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
        .expect("migrates through the staged version");
    conn.close().await.expect("bootstrap connection closes");
    database
}

/// Runs every remaining repository migration under the migration lease.
///
/// # Panics
/// Panics when the lease or a migration fails.
async fn migrate(pool: &sqlx::PgPool) {
    let mut lease = wyrd_sql::OperatorPool::from(pool.clone())
        .migration_lease(wyrd_sql::MIGRATION_LEASE_WAIT)
        .await
        .expect("migration lease");
    let migrated = wyrd_sql::migrate(&mut lease).await;
    lease.release().await.expect("lease releases");
    migrated.expect("the remaining migrations apply");
}

/// Inserts a tenant directly, as the platform does before any Gateway use.
///
/// # Panics
/// Panics when the insert fails.
async fn insert_tenant(pool: &sqlx::PgPool, tenant: DataTenantId, slug: &str) {
    sqlx::query(
        "INSERT INTO platform.tenants (data_tenant_id, slug, display_name, status) \
         VALUES ($1, $2, $2, 'active')",
    )
    .bind(tenant.as_uuid())
    .bind(slug)
    .execute(pool)
    .await
    .expect("tenant inserts");
}

/// Appends one previous-release reservation document as the operator.
///
/// # Panics
/// Panics when the append fails.
async fn append_old(conn: &mut sqlx::PgConnection, tenant: DataTenantId, kind: &str, entry: Value) {
    sqlx::query(
        "INSERT INTO wyrd.gateway_accounting_entries \
         (data_tenant_id, entry_id, call_id, kind, entry) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(tenant.as_uuid())
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .bind(kind)
    .bind(entry)
    .execute(conn)
    .await
    .expect("previous-release entry appends");
}

/// A previous-release reservation of `reserved` in `period`, settled at
/// `actual` when given; returns its creation and settlement documents.
fn old_reservation(
    tenant: DataTenantId,
    (start, end): (DateTime<Utc>, DateTime<Utc>),
    reserved: &str,
    actual: Option<&str>,
) -> (Value, Option<Value>) {
    let reservation = Uuid::now_v7();
    let created = json!({"budget_reservation_created": {
        "entry_id": Uuid::now_v7(),
        "reservation_id": reservation,
        "call_id": Uuid::now_v7(),
        "data_tenant_id": tenant.as_uuid(),
        "subject": "tenant",
        "reserved_cost": reserved,
        "currency": "USD",
        "created_at": start,
        "period_start": start,
        "period_end": end,
        "expires_at": end,
    }});
    let settled = actual.map(|actual| {
        json!({"budget_reservation_settled": {
            "entry_id": Uuid::now_v7(),
            "reservation_id": reservation,
            "call_id": Uuid::now_v7(),
            "data_tenant_id": tenant.as_uuid(),
            "actual_cost": actual,
            "released_cost": "0",
            "currency": "USD",
            "settled_at": start,
        }})
    });
    (created, settled)
}

/// The drained cutover folds each tenant's unfinished budget periods from
/// the previous-release ledger into one aggregate under the reserved
/// migration server, charging settled actual cost and otherwise the full
/// reserved cost, so total spend is conserved; ended periods are not
/// carried; the old ledger with its priced entry and pricing foreign key,
/// and both old functions, are gone, and the price version the entry
/// referenced is untouched.
///
/// The schema stops at the version before the migration, the ledger is
/// staged there, and then the repository migration runs.
///
/// # Panics
/// Panics when a migration or statement fails, or the migrated state
/// differs from the conserved spend.
#[tokio::test]
async fn gateway_cache_spend_cutover() {
    let database = migrated_to(PRE_SPEND_VERSION).await;
    let pool = database.migrator_pool();
    let (tenant, other) = (DataTenantId::new_v7(), DataTenantId::new_v7());
    let day = today();
    let month = (day.0, day.0 + TimeDelta::days(31));
    let ended = (day.0 - TimeDelta::days(1), day.0);
    insert_tenant(pool, tenant, "spend-cutover").await;
    insert_tenant(pool, other, "spend-cutover-other").await;
    {
        let mut tx = pool.begin().await.expect("seed begins");
        sqlx::query("SET LOCAL app.operator = 'on'")
            .execute(&mut *tx)
            .await
            .expect("operator session");
        let staged = [
            (tenant, day, "0.010", Some("0.004")),
            (tenant, day, "0.003", None),
            (tenant, month, "0.020", Some("0.025")),
            (tenant, ended, "5", None),
            (other, day, "0.007", None),
        ];
        for (owner, period, reserved, actual) in staged {
            let (created, settled) = old_reservation(owner, period, reserved, actual);
            append_old(&mut tx, owner, "budget_reservation_created", created).await;
            if let Some(settled) = settled {
                append_old(&mut tx, owner, "budget_reservation_settled", settled).await;
            }
        }
        sqlx::query(
            "INSERT INTO wyrd.gateway_model_pricing \
             (data_tenant_id, deployment, model, version, effective_at, active, entry) \
             VALUES ($1, 'dep', 'm', 'v1', now(), true, '{}')",
        )
        .bind(tenant.as_uuid())
        .execute(&mut *tx)
        .await
        .expect("price version seeds");
        sqlx::query(
            "INSERT INTO wyrd.gateway_accounting_entries \
             (data_tenant_id, entry_id, call_id, kind, deployment, model, pricing_version, entry) \
             VALUES ($1, $2, $3, 'attempt_accounted', 'dep', 'm', 'v1', '{}')",
        )
        .bind(tenant.as_uuid())
        .bind(Uuid::now_v7())
        .bind(Uuid::now_v7())
        .execute(&mut *tx)
        .await
        .expect("priced entry appends");
        tx.commit().await.expect("seed commits");
    }

    migrate(pool).await;

    let mut tx = pool.begin().await.expect("read begins");
    sqlx::query("SET LOCAL app.operator = 'on'")
        .execute(&mut *tx)
        .await
        .expect("operator session");
    let rows: Vec<SpendRow> = sqlx::query_as(
        "SELECT data_tenant_id, subject, target, period_start, period_end, server_id, spend::text \
           FROM wyrd.gateway_usage_spend ORDER BY data_tenant_id = $1 DESC, period_end",
    )
    .bind(tenant.as_uuid())
    .fetch_all(&mut *tx)
    .await
    .expect("spend reads");
    let migration = Uuid::from_u128(1);
    let row = |owner: DataTenantId, (start, end): (DateTime<Utc>, DateTime<Utc>), total: &str| {
        (
            owner.as_uuid(),
            json!("tenant"),
            json!("all"),
            start,
            end,
            migration,
            total.to_owned(),
        )
    };
    let mut expected = vec![
        row(tenant, day, "0.007"),
        row(tenant, month, "0.025"),
        row(other, day, "0.007"),
    ];
    expected.sort_by_key(|r| (r.0 != tenant.as_uuid(), r.4));
    assert_eq!(
        rows, expected,
        "settled actual plus unsettled reserve, per tenant and period, \
         counted against every call"
    );

    let (ledger, admit, settle): (Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT to_regclass('wyrd.gateway_accounting_entries')::text, \
                to_regprocedure('wyrd.gateway_admit(uuid,uuid,timestamptz,timestamptz,timestamptz,jsonb,jsonb)')::text, \
                to_regprocedure('wyrd.gateway_settle(uuid,uuid,timestamptz,timestamptz,timestamptz,jsonb,jsonb,boolean)')::text",
    )
    .fetch_one(&mut *tx)
    .await
    .expect("catalog reads");
    assert_eq!(
        (ledger, admit, settle),
        (None, None, None),
        "the old ledger and functions are gone"
    );
    let prices: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wyrd.gateway_model_pricing WHERE data_tenant_id = $1",
    )
    .bind(tenant.as_uuid())
    .fetch_one(&mut *tx)
    .await
    .expect("prices read");
    assert_eq!(prices, 1, "the referenced price version is untouched");
}

/// The batch projection migration reduces each stored provider batch to its
/// bound id and the routing and lifecycle members given as strings or nulls,
/// keeps a pending claim's object absent, and afterwards the table refuses
/// any write of a fuller object.
///
/// # Panics
/// Panics when a migration or statement fails, the backfill keeps another
/// member, or an unprojected write is accepted.
#[tokio::test]
async fn gateway_cache_batch_storage() {
    let database = migrated_to(PRE_PROJECTION_VERSION).await;
    let pool = database.migrator_pool();
    let tenant = DataTenantId::new_v7();
    insert_tenant(pool, tenant, "batch-projection").await;
    let (bound, pending) = (Uuid::now_v7(), Uuid::now_v7());
    let operator = || async {
        let mut tx = pool.begin().await.expect("begins");
        sqlx::query("SET LOCAL app.operator = 'on'")
            .execute(&mut *tx)
            .await
            .expect("operator session");
        tx
    };
    let mut tx = operator().await;
    for (batch, upstream, object) in [
        (
            bound,
            Some("b-up"),
            Some(
                json!({"id": "b-other", "object": "batch", "status": "completed",
                        "output_file_id": "o-up", "error_file_id": null, "input_file_id": 7,
                        "request_counts": {"total": 2}, "metadata": {"team": "a"}}),
            ),
        ),
        (pending, None, None),
    ] {
        sqlx::query(
            "INSERT INTO wyrd.gateway_batches (data_tenant_id, batch_id, request_sha256, \
             file_id, model, deployment, upstream_batch_id, batch) \
             VALUES ($1, $2, $3, $4, 'openai/m', 'openai', $5, $6)",
        )
        .bind(tenant.as_uuid())
        .bind(batch)
        .bind(batch.to_string())
        .bind(Uuid::now_v7())
        .bind(upstream)
        .bind(object)
        .execute(&mut *tx)
        .await
        .expect("previous-release batch inserts");
    }
    tx.commit().await.expect("seed commits");

    migrate(pool).await;

    let mut tx = operator().await;
    let stored: Vec<(Uuid, Option<Value>)> = sqlx::query_as(
        "SELECT batch_id, batch FROM wyrd.gateway_batches ORDER BY batch_id = $1 DESC",
    )
    .bind(bound)
    .fetch_all(&mut *tx)
    .await
    .expect("batches read");
    assert_eq!(
        stored,
        vec![
            (
                bound,
                Some(
                    json!({"id": "b-up", "object": "batch", "status": "completed",
                            "output_file_id": "o-up", "error_file_id": null})
                )
            ),
            (pending, None),
        ]
    );
    let refused = sqlx::query(
        "UPDATE wyrd.gateway_batches \
            SET batch = batch || '{\"request_counts\": {\"total\": 2}}' WHERE batch_id = $1",
    )
    .bind(bound)
    .execute(&mut *tx)
    .await;
    assert!(
        refused.is_err_and(|error| error
            .to_string()
            .contains("gateway_batches_batch_projection")),
        "a fuller object is refused"
    );
}
