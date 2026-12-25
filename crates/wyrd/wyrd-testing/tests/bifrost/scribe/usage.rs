//! Tenant ingress accounting from accepted rows to the tenant usage read.
//!
//! Each journey appends rows of known logical size through the public ingest
//! door, publishes them through the pod's own Scribe, records the published
//! summaries through the background projector, and reads the tenant's usage
//! through the public Rust client. Restart and an ambiguous publication
//! restore and reconcile staged summaries without counting them twice.

use std::sync::Arc;
use std::time::Duration;

use arrow::array::{AsArray as _, Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use bifrost_oracle::catalog::{
    CreateTableRequest, TableRef, reset_cut_reads_for_test, reset_metadata_reads_for_test,
};
use bifrost_oracle::namespaces::BifrostNamespace;
use bifrost_oracle::tables::{DomainTable, StorageHourlyTable};
use bifrost_oracle::usage::{UsageEmitter as _, UsageEntry, UsageSummary};
use chrono::{DurationRound as _, Utc};
use object_store::{ObjectStore, ObjectStoreExt as _};
use uuid::Uuid;
use wyrd_client::usage::{Usage, UsageGranularity, UsageQuery, UsageReport, UsageSource};
use wyrd_server_analytics::usage::service::UsageReports;
use wyrd_server_bifrost::config::BifrostRuntimeRole;
use wyrd_server_outbox::usage::ScribeUsageEmitter;
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::AccountingPeriod;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::storage::{EffectTime, ObjectDetail, ObjectState, UploadId};
use wyrd_spec::tenant_policy::UsagePricingDocument;
use wyrd_spec::usage::{USAGE_HOURLY_TABLE, USAGE_METER_VERSION};
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_sql::queries::storage::admin::coverage;
use wyrd_sql::queries::tenant_policies;
use wyrd_storage::recorded::{ObjectRecorder, ObjectScope, RecordedObjectStore};
use wyrd_storage::tenant_path;
use wyrd_testing::StatementCapture;
use wyrd_testing::WyrdTestServer;
use wyrd_testing::bifrost::{BifrostClusterSpec, WyrdTestCluster};
use wyrd_testing::gateway_harness;

use bifrost_oracle::scribe::persistence::PersistenceFaults;

use super::recovery::{await_wal_retired, wal_segments};
use super::support::{
    append_batch, await_persistence_drained, endpoint_client, published_rows, tenant_key,
    unique_table,
};

/// Logical bytes of [`rows`]: three 8-byte integers and six UTF-8 bytes.
const BYTES: u64 = 3 * 8 + 6;

/// Registers a two-column custom table for `tenant` and returns its name.
async fn register(server: &WyrdTestServer, tenant: DataTenantId) -> String {
    register_named(server, tenant, &unique_table("usage")).await
}

/// Registers the two-column custom table `name` for `tenant` and returns its
/// qualified name.
async fn register_named(server: &WyrdTestServer, tenant: DataTenantId, name: &str) -> String {
    server
        .create_bifrost_table_for_test(CreateTableRequest {
            table: TableRef::new(BifrostNamespace::Datasets, name),
            user_fields: vec![
                Field::new("value", DataType::Int64, false),
                Field::new("label", DataType::Utf8, false),
            ],
            tenant,
            attribution: wyrd_spec::auth::Attribution::unresolved(),
            physical_layout: None,
        })
        .await
        .expect("the catalog registers the custom table");
    format!("{}.{name}", BifrostNamespace::Datasets.as_str())
}

/// Three rows of [`BYTES`] logical bytes.
fn rows() -> RecordBatch {
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("value", DataType::Int64, false),
            Field::new("label", DataType::Utf8, false),
        ])),
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3])),
            Arc::new(StringArray::from(vec!["a", "bb", "ccc"])),
        ],
    )
    .expect("the usage batch builds")
}

/// The last day's hourly usage of `usage`'s tenant.
async fn read(usage: &Usage) -> UsageReport {
    let now = Utc::now();
    usage
        .read(&UsageQuery {
            from: now - chrono::TimeDelta::days(1),
            to: now,
            granularity: UsageGranularity::Hour,
        })
        .await
        .expect("the tenant reads its usage")
}

/// `report`'s custom-data bytes and rows.
fn custom(report: &UsageReport) -> (u64, u64) {
    report
        .totals
        .iter()
        .find(|total| total.source == UsageSource::CustomData)
        .map_or((0, 0), |total| (total.bytes, total.rows))
}

/// The standalone bytes `report` says are stored now.
///
/// # Panics
/// Panics when the report has no capacity measurement.
fn standalone(report: &UsageReport) -> u64 {
    report
        .storage
        .as_ref()
        .expect("current storage is measured")
        .standalone_bytes
}

/// The pod's direct Scribe usage emitter.
fn emitter(server: &WyrdTestServer) -> ScribeUsageEmitter {
    ScribeUsageEmitter::new(Arc::clone(server.state().bifrost.scribe_outbox()))
}

/// Publish what the pod accepted and reconcile storage until `usage` reports
/// `expected` custom-data bytes, then return the report.
///
/// # Panics
/// Panics when the totals do not reach `expected` within the bound, or
/// overshoot it.
async fn project_until(server: &WyrdTestServer, usage: &Usage, expected: u64) -> UsageReport {
    for _ in 0..40 {
        server.project_usage().await.expect("usage projects");
        let report = read(usage).await;
        let (bytes, _) = custom(&report);
        assert!(
            bytes <= expected,
            "usage never overshoots: {bytes} > {expected}"
        );
        if bytes == expected {
            return report;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("usage did not reach {expected} custom-data bytes");
}

/// Accepted rows are counted once, at their logical size, through staging,
/// publication, and delivery; a retried append, a second publication, and a
/// second projection pass add nothing, stored files are reported apart and
/// never as standalone object storage, the read is tenant-isolated, a member
/// holding only `usage:read` reads the summary but no raw usage or inventory
/// table, and a caller without `usage:read` is refused.
///
/// # Panics
/// Panics when a total, isolation, or refusal differs from the story.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn accepted_rows_are_counted_once_and_read_by_their_tenant() {
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let table = register(&server, tenant).await;
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    let batch_id = Uuid::now_v7();
    append_batch(&client, &table, batch_id, &rows())
        .await
        .expect("the rows are accepted");
    append_batch(&client, &table, batch_id, &rows())
        .await
        .expect("the retried batch is absorbed");

    let before = read(&usage).await;
    assert_eq!(
        custom(&before),
        (0, 0),
        "nothing is recorded before Scribe publishes the generation"
    );
    assert!(before.provisional, "a range reaching now is provisional");

    let report = project_until(&server, &usage, BYTES).await;
    assert_eq!(
        custom(&report),
        (BYTES, 3),
        "the rows count once at their logical size"
    );
    assert_eq!(report.meter_version, 1);
    assert!(report.accounting_start <= Utc::now());
    assert!(report.retained_from < report.from);
    assert!(
        report.freshness.last_projected_at.is_some(),
        "a recorded delivery reports its projection time"
    );
    assert!(
        report
            .buckets
            .iter()
            .all(|bucket| bucket.start < report.to && bucket.start >= report.from),
        "every bucket lies in the range"
    );
    assert_eq!(
        (
            standalone(&report),
            report.storage_period.standalone_byte_microseconds.as_str()
        ),
        (0, "0"),
        "Bifrost files are never standalone object storage"
    );
    let stored = report.storage.as_ref().expect("current storage");
    assert!(
        stored.stored_bytes > 0,
        "published tables report their stored files"
    );
    assert!(stored.measured_at <= Utc::now());
    assert!(
        stored.provisional && report.storage_period.provisional,
        "current storage and a range reaching now may still change"
    );

    server.project_usage().await.expect("usage re-projects");
    assert_eq!(
        custom(&read(&usage).await),
        (BYTES, 3),
        "republishing and reprojecting adds nothing"
    );

    let other = server
        .seed_tenant(&unique_table("usage_other"))
        .await
        .expect("a second tenant is seeded");
    let stranger =
        Usage::connect_with(&endpoint_client(&server, &tenant_key(&server, other).await))
            .await
            .expect("usage connects");
    record_objects(&server, tenant, 3, 100).await;
    server
        .flush_bifrost()
        .await
        .expect("inventory rows publish");
    assert_eq!(
        standalone(&read(&usage).await),
        300,
        "this tenant's recorded objects are its standalone storage"
    );
    let theirs = read(&stranger).await;
    assert_eq!(
        (
            custom(&theirs),
            theirs.storage.map_or(0, |stored| stored.standalone_bytes)
        ),
        ((0, 0), 0),
        "another tenant never sees this tenant's usage or stored objects"
    );

    server
        .seed_role("usage_reader", &[wyrd_runtime::Permission::usage_read()])
        .await
        .expect("the usage-only role seeds");
    let member = server
        .bootstrap_service_in_tenant(tenant, &unique_table("usage_only"), &["usage_reader"])
        .await
        .expect("a usage-only member bootstraps");
    let member = endpoint_client(&server, member.api_key().expect("service API key"));
    let summary = read(&Usage::connect_with(&member).await.expect("usage connects")).await;
    let admins = read(&usage).await;
    assert_eq!(
        (custom(&summary), standalone(&summary)),
        (custom(&admins), standalone(&admins)),
        "a member holding only usage:read reads the tenant's summary"
    );
    for table in [USAGE_HOURLY_TABLE, "bifrost.storage.objects"] {
        let refused = wyrd_client::Bifrost::query_only(&member)
            .sql(&format!("SELECT count(*) FROM {table}"), &[])
            .await
            .expect_err("the summary grants no raw table read");
        assert_eq!(
            wyrd_spec::error::WyrdError::from(&refused).code(),
            "WYRD_PERMISSION_403_DENIED_RBAC",
            "a usage-only member cannot query {table}"
        );
    }

    let unprivileged = server
        .bootstrap_service_in_tenant(tenant, &unique_table("usage_none"), &[])
        .await
        .expect("an unprivileged service bootstraps");
    let refused = Usage::connect_with(&endpoint_client(
        &server,
        unprivileged.api_key().expect("service API key"),
    ))
    .await
    .expect("usage connects")
    .read(&UsageQuery {
        from: Utc::now() - chrono::TimeDelta::hours(1),
        to: Utc::now(),
        granularity: UsageGranularity::Hour,
    })
    .await
    .expect_err("a caller without usage:read is refused");
    assert_eq!(refused.code(), "WYRD_PERMISSION_403_DENIED_RBAC");

    let invalid = usage
        .read(&UsageQuery {
            from: Utc::now() - chrono::TimeDelta::days(40),
            to: Utc::now(),
            granularity: UsageGranularity::Hour,
        })
        .await
        .expect_err("an over-long hourly range is refused");
    assert_eq!(invalid.code(), "WYRD_SPEC_400_VALIDATION");

    server.shutdown().await.expect("the pod stops");
}

/// The `kind` rows of an EXPLAIN result, `logical_plan` or `physical_plan`,
/// joined.
///
/// # Panics
/// Panics when the result has no text `plan_type` or `plan` column.
fn plan_text(plan: &[RecordBatch], kind: &str) -> String {
    plan.iter()
        .flat_map(|batch| {
            let column = |name: &str| {
                batch
                    .column_by_name(name)
                    .and_then(|column| column.as_string_opt::<i32>())
                    .expect("an EXPLAIN text column")
                    .clone()
            };
            let (kinds, texts) = (column("plan_type"), column("plan"));
            (0..batch.num_rows())
                .filter(|&row| kinds.value(row) == kind)
                .map(|row| texts.value(row).to_owned())
                .collect::<Vec<_>>()
        })
        .collect()
}

/// How many of the captured `statements` contain `needle`.
fn count(statements: &[(String, String)], needle: &str) -> usize {
    statements
        .iter()
        .filter(|(_, sql)| sql.contains(needle))
        .count()
}

/// Records `count` standalone File objects of `size` bytes each for
/// `tenant`, one completed fact per distinct path.
///
/// # Panics
/// Panics when the inventory write is not acknowledged.
async fn record_objects(server: &WyrdTestServer, tenant: DataTenantId, count: usize, size: u64) {
    let wyrd_storage::settings::BackendConfig::Local { root } =
        server.state().storage.backend_config()
    else {
        panic!("test server must use local storage backend");
    };
    let payload = vec![b'x'; usize::try_from(size).expect("size fits usize")];
    for _ in 0..count {
        let path = tenant_path::evidence(
            tenant,
            &Sha256Hex::new(&"ab".repeat(32)).expect("a canonical digest"),
            &UploadId::from_uuid(Uuid::now_v7()),
        );
        let full = root.join(path.full.as_str());
        std::fs::create_dir_all(full.parent().expect("parent dir")).expect("creates parent dir");
        std::fs::write(&full, &payload).expect("writes standalone object");
        server
            .record_object_for_test(&path, ObjectState::Completed, size, ObjectDetail::default())
            .await
            .expect("the object records");
    }
    wyrd_server_registry::storage::reconciler::StorageReconciler::new(
        server.state().registry().clone(),
        server.operator_pool(),
    )
    .tick()
    .await;
}

/// Schedules `tenant`'s fixture pricing as the operator does, pricing this
/// month, and returns its revision.
///
/// # Panics
/// Panics when the pricing cannot be written or backdated.
async fn price(server: &WyrdTestServer, tenant: DataTenantId) -> uuid::Uuid {
    let spec = serde_json::json!({
        "currency": "USD",
        "base_fee": "12.5",
        "bifrost_ingress": {
            "included_bytes": 0,
            "overage": { "amount": "0.25", "per_bytes": 1_073_741_824_u64 },
        },
        "object_storage": { "included_gib_month": "0", "overage_per_gib_month": "0.023" },
    });
    price_from(server, tenant, spec, 1).await
}

/// Schedules `spec` as `tenant`'s pricing and backdates it `months` months, one
/// of which prices this month, and returns its revision.
///
/// # Panics
/// Panics when the pricing cannot be decoded, written or backdated.
async fn price_from(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    spec: serde_json::Value,
    months: u32,
) -> uuid::Uuid {
    let document: UsagePricingDocument =
        serde_json::from_value(serde_json::json!({ "schema_version": "1", "spec": spec }))
            .expect("the pricing decodes");
    let operator = server.operator_pool();
    let mut conn = operator
        .begin_platform_audited()
        .await
        .expect("an operator connection opens");
    let row = tenant_policies::put_usage_pricing(&mut conn, tenant, &document)
        .await
        .expect("the operator schedules pricing");
    conn.commit().await.expect("the pricing commits");
    server
        .backdate_usage_pricing_for_test(tenant, months)
        .await
        .expect("the pricing takes effect");
    row.revision
}

/// One usage read issues exactly three report-owned PostgreSQL data reads,
/// the accounting start, the tenant's state, and its SYSTEM principal with
/// the pricing pinned to the range's month in one statement, each once and
/// no other beside transaction control and Oracle's own cut reads,
/// whatever its range or the tenant's inventory size and with pricing
/// configured; a cold read looks up at most two table registrations and a
/// warm read none; current storage is the same whatever range is selected;
/// and only the calendar-month range carries an estimate, under the
/// pinned revision, whose ingress charge is unknown, with the total, while
/// the month's ingress is not completely measured.
///
/// # Panics
/// Panics when the process already has a global subscriber, the pod cannot
/// start, a read issues another number of those statements, current
/// storage changes with the selected range or misses a recorded object, or
/// an estimate differs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_resolves_its_principal_state_and_accounting_start_once() {
    let statements = StatementCapture::installed(&["read_usage", "read_usage_summary"]);
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let token = gateway_harness::token(&server, "usage-summary", &["admin"]).await;
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    let revision = price(&server, tenant).await;
    let table = register(&server, tenant).await;
    append_batch(&client, &table, Uuid::now_v7(), &rows())
        .await
        .expect("the rows are accepted");
    project_until(&server, &usage, BYTES).await;

    for (objects, recorded) in [(1, 1), (50, 49)] {
        record_objects(&server, tenant, recorded, 100).await;
        server.flush_bifrost().await.expect("accepted rows publish");
        statements.take();
        // A first read warms the pod's registration cache.
        read(&usage).await;
        let _ = statements.take_submissions();
        let lookups = count(&statements.take(), "FROM vala.bifrost_tables");
        assert!(
            lookups <= 2,
            "a cold read looks up at most two table registrations, not {lookups}"
        );
        let now = Utc::now();
        let (month_start, month_end) = AccountingPeriod::CalendarMonthUtc
            .bounds(now)
            .expect("this month");
        let mut stored = Vec::new();
        for (from, to, granularity) in [
            (
                now - chrono::TimeDelta::hours(1),
                now,
                UsageGranularity::Hour,
            ),
            (
                now - chrono::TimeDelta::days(366),
                now,
                UsageGranularity::Day,
            ),
            (month_start, month_end, UsageGranularity::Day),
        ] {
            let report = usage
                .read(&UsageQuery {
                    from,
                    to,
                    granularity,
                })
                .await
                .expect("the tenant reads its usage");
            stored.push(standalone(&report));
            assert_eq!(
                statements.take_submissions(),
                2,
                "a {granularity:?} read over {objects} objects submits two aggregates"
            );
            let read = statements.take();
            let data_reads = read
                .iter()
                .map(|(_, sql)| sql.trim_start())
                .filter(|sql| sql.starts_with("SELECT") || sql.starts_with("WITH"))
                .filter(|sql| !sql.contains("vala.oracle_read_table_cut"))
                .count();
            assert_eq!(
                data_reads, 4,
                "a {granularity:?} read over {objects} objects issues exactly four \
                 report-owned data SELECTs (accounting/watermark, retention, SYSTEM+pricing, storage summary) \
                 beside Oracle's own cut reads: {read:#?}"
            );
            assert_eq!(
                (
                    count(&read, "SELECT accounting_start FROM vala.usage_accounting"),
                    count(&read, "FROM wyrd.tenant_storage_summary"),
                    count(&read, "principal_kind = 'system'"),
                    read.iter()
                        .filter(|(_, sql)| sql.contains("principal_kind = 'system'")
                            && sql.contains("FROM wyrd.usage_pricing_revisions"))
                        .count(),
                    count(&read, "usage_pricing_revisions"),
                ),
                (1, 1, 1, 1, 1),
                "a {granularity:?} read over {objects} objects reads its accounting start, \
                 storage summary, and SYSTEM principal with its month's pricing once each"
            );
            if from == month_start {
                let estimate = report.estimate.expect("a priced month is estimated");
                assert_eq!(estimate.pricing_revision.as_uuid(), revision);
                assert_eq!(estimate.currency.as_str(), "USD");
                assert_eq!(estimate.base_amount.as_str(), "12.5");
                assert!(estimate.provisional, "the month has not ended");
                let complete =
                    report.accounting_start <= month_start && report.retained_from <= month_start;
                assert_eq!(
                    estimate.ingress_amount.is_some(),
                    complete,
                    "ingress is charged only when the whole month is measured"
                );
                assert_eq!(
                    estimate.storage_amount.is_some(),
                    report.storage_period.complete,
                    "storage is charged only when every due hour is proven"
                );
                assert_eq!(
                    estimate.total_amount.is_some(),
                    complete && report.storage_period.complete,
                    "an unknown charge is never a claimed total"
                );
            } else {
                assert_eq!(report.estimate, None, "only a calendar month is estimated");
            }
            assert_eq!(
                count(&read, "FROM vala.bifrost_tables"),
                0,
                "a warm read looks up no table registration"
            );
        }
        assert_eq!(
            stored,
            [100 * objects; 3],
            "current storage is every recorded object whatever range is selected"
        );

        // The overview's narrower summary is cheaper still, at either size.
        let summary = summarize(&server, &token).await;
        let read = statements.take();
        let (cuts, metadata): (Vec<_>, Vec<_>) = read
            .iter()
            .map(|(_, sql)| sql.trim_start())
            .filter(|sql| sql.starts_with("SELECT") || sql.starts_with("WITH"))
            .partition(|sql| sql.contains("vala.oracle_read_table_cut"));
        assert_eq!(
            metadata.len(),
            3,
            "a summary over {objects} objects issues three metadata reads: {read:#?}"
        );
        assert!(cuts.len() <= 1, "a summary aggregates one table: {read:#?}");
        assert_eq!(
            statements.take_submissions(),
            1,
            "a summary over {objects} objects submits one aggregate"
        );
        assert_eq!(summary.from, month_start_of(Utc::now()));
        let custom = summary
            .totals
            .iter()
            .find(|total| total.source == UsageSource::CustomData)
            .expect("every source has a total");
        assert_eq!((custom.bytes, custom.rows), (BYTES, 3));
        assert_eq!(
            summary
                .storage
                .expect("storage is measured")
                .standalone_bytes,
            100 * objects
        );
    }

    server.shutdown().await.expect("the pod stops");
}

/// The first tenant's overview summary, read over HTTP with `token`.
///
/// # Panics
/// Panics when the summary is not served.
async fn summarize(server: &WyrdTestServer, token: &str) -> wyrd_spec::usage::UsageSummary {
    let url = format!(
        "{}/v1/tenants/test-tenant-1/usage/summary",
        server.base_url().expect("a bound server has a URL")
    );
    reqwest::Client::new()
        .get(url)
        .header("x-wyrd-access-token", format!("Bearer {token}"))
        .send()
        .await
        .expect("the summary answers")
        .error_for_status()
        .expect("the summary is served")
        .json()
        .await
        .expect("the summary decodes")
}

/// Tables whose lock makes each metadata read of a report wait at its own
/// statement: accounting, retention, pricing and storage coverage.
const REPORT_METADATA: [&str; 4] = [
    "vala.usage_accounting",
    "vala.table_expiration_policies",
    "wyrd.usage_pricing_revisions",
    "wyrd.storage_coverage",
];

/// Tables whose lock makes each metadata read of a summary wait at its own
/// statement: accounting, the SYSTEM principal and storage coverage.
const SUMMARY_METADATA: [&str; 3] = [
    "vala.usage_accounting",
    "wyrd.auth_service_accounts",
    "wyrd.storage_coverage",
];

/// The table every Oracle read cut waits at.
const READ_CUT: &str = "vala.bifrost_table_publication_revisions";

/// Holds an exclusive lock on `tables`, so any read of one waits for it.
///
/// # Panics
/// Panics when the lock cannot be taken.
async fn hold(pool: &sqlx::PgPool, tables: &[&str]) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut lock = pool.begin().await.expect("the lock transaction begins");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "LOCK TABLE {} IN ACCESS EXCLUSIVE MODE",
        tables.join(", ")
    )))
    .execute(&mut *lock)
    .await
    .expect("the tables lock");
    lock
}

/// Waits until `readers` backends wait to read `tables`, one per table when
/// there are several, all at the same instant.
///
/// # Panics
/// Panics when they never wait together, as reads issued one after another
/// do not.
async fn await_waiting_readers(pool: &sqlx::PgPool, tables: &[&str], readers: i64) {
    let mut waiting = (0, 0);
    for _ in 0..200 {
        waiting = sqlx::query_as(
            "SELECT count(DISTINCT pid), count(DISTINCT relation) FROM pg_locks \
              WHERE NOT granted AND mode = 'AccessShareLock' \
                AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                AND relation = ANY($1::text[]::regclass[])",
        )
        .bind(tables)
        .fetch_one(pool)
        .await
        .expect("lock waiters read");
        if waiting.0 >= readers && waiting.1 == i64::try_from(tables.len()).expect("a count") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{readers} reads of {tables:?} never waited together, only {waiting:?}");
}

/// A report's four metadata reads wait together, and only once all four
/// answered do its two aggregates start, which then also wait together. A
/// summary's three wait together too, before its one aggregate. A caller that
/// leaves during the metadata wave causes no aggregate, and one that leaves
/// while the aggregates collect ends them and frees what they held.
///
/// Each wave is held at a lock its reads need, so a read that waited for a
/// sibling would leave fewer waiting than the wave has.
///
/// # Panics
/// Panics when a wave is serial, an aggregate starts before the metadata
/// answered or after its caller left, an abandoned aggregate runs on, or the
/// released report fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reports_metadata_and_aggregates_each_run_as_one_wave() {
    let statements = StatementCapture::installed(&["read_usage", "read_usage_summary"]);
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let token = gateway_harness::token(&server, "usage-waves", &["admin"]).await;
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    let table = register(&server, tenant).await;
    append_batch(&client, &table, Uuid::now_v7(), &rows())
        .await
        .expect("the rows are accepted");
    project_until(&server, &usage, BYTES).await;
    record_objects(&server, tenant, 1, 100).await;
    server.flush_bifrost().await.expect("accepted rows publish");
    let fixture = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool");
    // Two locks are held while a third connection watches their waiters.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(3)
        .connect_with((*fixture.connect_options()).clone())
        .await
        .expect("the lock pool connects");

    let _ = statements.take_submissions();
    let metadata = hold(&pool, &REPORT_METADATA).await;
    let abandoned = tokio::spawn({
        let usage = usage.clone();
        async move { read(&usage).await }
    });
    await_waiting_readers(&pool, &REPORT_METADATA, 4).await;
    abandoned.abort();
    assert!(abandoned.await.expect_err("aborted").is_cancelled());
    // The server learns of a closed connection only through its socket.
    tokio::time::sleep(Duration::from_millis(500)).await;
    metadata.rollback().await.expect("the metadata unlocks");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        statements.take_submissions(),
        0,
        "a caller that left during the metadata wave starts no aggregate"
    );

    // Every node forgets its read cuts, so both aggregates must read one.
    sqlx::query("SELECT pg_notify('bifrost_cut', '')")
        .execute(&pool)
        .await
        .expect("the cut caches reset");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let cuts = hold(&pool, &[READ_CUT]).await;
    let metadata = hold(&pool, &REPORT_METADATA).await;
    let report = tokio::spawn({
        let usage = usage.clone();
        async move { read(&usage).await }
    });
    await_waiting_readers(&pool, &REPORT_METADATA, 4).await;
    assert_eq!(
        statements.take_submissions(),
        0,
        "no aggregate starts before the metadata answered"
    );
    metadata.rollback().await.expect("the metadata unlocks");
    await_waiting_readers(&pool, &[READ_CUT], 2).await;
    assert_eq!(
        statements.take_submissions(),
        2,
        "both aggregates are in flight together"
    );
    cuts.rollback().await.expect("the cuts unlock");
    assert_eq!(
        custom(&report.await.expect("the report answers")),
        (BYTES, 3)
    );

    let _ = statements.take_submissions();
    let metadata = hold(&pool, &SUMMARY_METADATA).await;
    let (summary, ()) = tokio::join!(summarize(&server, &token), async {
        await_waiting_readers(&pool, &SUMMARY_METADATA, 3).await;
        assert_eq!(statements.take_submissions(), 0);
        metadata.rollback().await.expect("the metadata unlocks");
    });
    assert_eq!(statements.take_submissions(), 1);
    let total = summary
        .totals
        .iter()
        .find(|total| total.source == UsageSource::CustomData);
    assert_eq!(
        total.map(|total| (total.bytes, total.rows)),
        Some((BYTES, 3))
    );

    abandon_collecting(&server, &usage).await;
    assert_eq!(custom(&read(&usage).await), (BYTES, 3));

    server.shutdown().await.expect("the pod stops");
}

/// Leaves a report while an aggregate is held inside an object read, and waits
/// until Oracle runs nothing and holds no memory. The read stays held
/// throughout, so only the cancellation can have ended the query.
///
/// # Panics
/// Panics when no aggregate is collecting, or one outlives its caller.
async fn abandon_collecting(server: &WyrdTestServer, usage: &Usage) {
    // Both aggregates then scan published files, planned from warm footers
    // and read anew.
    server.flush_bifrost().await.expect("the rows publish");
    read(usage).await;
    server
        .state()
        .bifrost_storage()
        .expect("the pod stores tables")
        .clear_data_cache_for_test();
    let engine = server
        .state()
        .bifrost_query()
        .expect("the pod queries")
        .engine();
    let held = server.object_reads_for_test().arm_stall();
    let collecting = tokio::spawn({
        let usage = usage.clone();
        async move { read(&usage).await }
    });
    tokio::time::timeout(Duration::from_secs(20), held.wait_until_reached())
        .await
        .expect("an aggregate reads its table's files");
    let running = engine.runtime_inspection();
    assert!(running.active_queries >= 1, "{running:?}");
    assert!(!collecting.is_finished(), "the report waits for it");

    collecting.abort();
    assert!(collecting.await.expect_err("aborted").is_cancelled());
    let mut left = engine.runtime_inspection();
    for _ in 0..100 {
        if (
            left.active_queries,
            left.queued_queries,
            left.reserved_memory_bytes,
        ) == (0, 0, 0)
        {
            held.release();
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        left = engine.runtime_inspection();
    }
    panic!("the abandoned aggregates still hold {left:?}");
}

/// A delivery whose sender stopped is taken over identical once its lease
/// lapses, and a delivery sent twice, as after a lost acknowledgement,
/// records its rows once.
///
/// # Panics
/// Panics when a resend or takeover changes the recorded totals.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resent_or_taken_over_delivery_counts_once() {
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    let now = Utc::now();
    let hour = now
        .duration_trunc(chrono::TimeDelta::hours(1))
        .unwrap_or(now);
    let delivery_id = Uuid::now_v7();
    let summary = UsageSummary {
        meter_version: USAGE_METER_VERSION,
        entries: vec![UsageEntry {
            accepted_at_micros: hour.timestamp_micros(),
            source: UsageSource::CustomData,
            bytes: BYTES,
            rows: 3,
            objects: 0,
        }],
    };
    let direct = emitter(&server);
    direct
        .emit(tenant, delivery_id, &summary)
        .await
        .expect("the first send is acknowledged");
    direct
        .emit(tenant, delivery_id, &summary)
        .await
        .expect("the resend under the same delivery id is absorbed");

    let report = project_until(&server, &usage, BYTES).await;
    assert_eq!(
        custom(&report),
        (BYTES, 3),
        "a resent delivery under the same id records its rows once"
    );

    server.shutdown().await.expect("the pod stops");
}

/// A stale resend of an identical delivery id after receipt cleanup still
/// counts once because reads deduplicate by `delivery_id`.
///
/// # Panics
/// Panics when the stale offer is not acknowledged or changes the totals.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stale_offer_after_takeover_and_cleanup_counts_once() {
    let data_root = tempfile::tempdir().expect("durable Bifrost data root");
    let builder =
        || WyrdTestServer::builder().with_durable_bifrost_data_root(data_root.path().to_path_buf());
    let server = builder().start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    let now = Utc::now();
    let hour = now
        .duration_trunc(chrono::TimeDelta::hours(1))
        .unwrap_or(now);
    let delivery_id = Uuid::now_v7();
    let summary = UsageSummary {
        meter_version: USAGE_METER_VERSION,
        entries: vec![UsageEntry {
            accepted_at_micros: hour.timestamp_micros(),
            source: UsageSource::CustomData,
            bytes: BYTES,
            rows: 3,
            objects: 0,
        }],
    };
    emitter(&server)
        .emit(tenant, delivery_id, &summary)
        .await
        .expect("first emission succeeds");
    server.project_usage().await.expect("usage records");
    assert_eq!(custom(&read(&usage).await), (BYTES, 3));
    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("the pod restarts on its retained data root");
    let usage = Usage::connect_with(&endpoint_client(
        &server,
        &tenant_key(&server, tenant).await,
    ))
    .await
    .expect("usage connects");
    let operator = server
        .state()
        .postgres
        .operator_pool()
        .expect("the pod owns an operator pool");

    let cleaned = sqlx::query(
        "DELETE FROM vala.scribe_batch_commits \
          WHERE logical_table_fqn = 'bifrost.system.usage_hourly'",
    )
    .execute(operator.pool())
    .await
    .expect("the resolved delivery's receipts are cleaned");
    assert!(
        cleaned.rows_affected() > 0,
        "the delivery's receipt is cleaned"
    );
    emitter(&server)
        .emit(tenant, delivery_id, &summary)
        .await
        .expect("the stale offer is appended");
    server
        .flush_bifrost()
        .await
        .expect("the stale offer publishes");
    assert_eq!(
        custom(&read(&usage).await),
        (BYTES, 3),
        "a stale offer after cleanup records nothing again"
    );

    server.shutdown().await.expect("the pod stops");
}

/// Summaries staged with their rows survive a restart and an ambiguous
/// publication, and count once.
///
/// Two batches are staged durably and the WAL that backed each is retired, so
/// after the stop the staged records are the only copy of the rows and their
/// summaries. The restarted pod's first publication commits while its caller
/// is told it failed; the retry reconciles the identical publication, which
/// records one contribution under its publication identity rather than two.
///
/// # Panics
/// Panics when the pod cannot start or restart, the WAL is not retired, the
/// armed fault does not fire, or the recorded totals differ from the rows
/// accepted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn staged_summaries_survive_restart_and_an_ambiguous_publication_once() {
    ambiguous_publication(true).await;
}

/// Replay a lost acknowledgement independently of the WAL retirement deadline.
///
/// # Panics
/// Panics if the armed fault does not fire or a contribution is lost or duplicated.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn console_ambiguous_publication() {
    ambiguous_publication(false).await;
}

/// Publish two distinct submissions of identical rows, accepted either side of
/// the middle of one hour, optionally restarting first.
///
/// The hour is one bucket of the report, but the recorded usage keeps each
/// submission at its own acceptance instant, so a boundary inside the hour
/// still separates them after replay and a lost acknowledgement.
///
/// # Panics
/// Panics if setup, fault injection or reconciliation fails.
async fn ambiguous_publication(restart: bool) {
    let data_root = tempfile::tempdir().expect("durable Bifrost data root");
    let faults = PersistenceFaults::default();
    let builder = || {
        WyrdTestServer::builder()
            .with_durable_bifrost_data_root(data_root.path().to_path_buf())
            .with_scribe_persistence_faults_for_test(faults.clone())
    };
    let server = builder().start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let name = unique_table("usage_staged");
    faults.target_table_for_test(&name);
    let table = register_named(&server, tenant, &name).await;
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let wal_root = server
        .scribe_wal_root_for_test()
        .expect("the pod composes a WAL")
        .to_path_buf();
    let scribe = server.bifrost_scribe().expect("the pod owns a Scribe");
    let accepted_hour = floor_hour(Utc::now()) - chrono::TimeDelta::hours(3);
    for minutes in [10, 50] {
        let at = accepted_hour + chrono::TimeDelta::minutes(minutes);
        let behind = (Utc::now() - at).to_std().expect("the hour has passed");
        scribe.shift_receipt_clock_back_for_test(behind);
        append_batch(&client, &table, Uuid::now_v7(), &rows())
            .await
            .expect("the rows are accepted");
        scribe.shift_receipt_clock_for_test(Duration::ZERO);
        let acknowledged = wal_segments(&wal_root);
        // The append's audit decision shares the WAL segment, so let the
        // outbox land before the freeze and stage alongside the run.
        server
            .settle_bifrost_outbox()
            .await
            .expect("the outbox settles");
        scribe
            .flush_writable_for_test()
            .await
            .expect("every writable bucket freezes");
        await_persistence_drained(&scribe).await;
        if restart {
            await_wal_retired(&acknowledged).await;
        }
    }
    assert_eq!(published_rows(&server, tenant, &name).await, 0);
    drop(scribe);

    let server = if restart {
        Box::pin(server.restart_bound(builder()))
            .await
            .expect("the pod restarts on its retained data root")
    } else {
        server
    };
    let usage = Usage::connect_with(&endpoint_client(
        &server,
        &tenant_key(&server, tenant).await,
    ))
    .await
    .expect("usage connects");
    faults.fail_next_post_commit_response();
    let ambiguous = server
        .flush_bifrost()
        .await
        .expect_err("the committed publication's lost response surfaces");
    assert!(
        ambiguous
            .to_string()
            .contains("test client lost the committed publication response"),
        "the armed fault fired: {ambiguous:?}"
    );
    let report = project_until(&server, &usage, 2 * BYTES).await;
    assert_eq!(
        custom(&report),
        (2 * BYTES, 6),
        "restored and reconciled rows count once each"
    );
    assert_eq!(
        report
            .buckets
            .iter()
            .filter(|bucket| bucket.source == UsageSource::CustomData)
            .map(|bucket| (bucket.start, bucket.bytes))
            .collect::<Vec<_>>(),
        [(accepted_hour, 2 * BYTES)],
        "identical submissions count in the hour both were first accepted"
    );
    let recorded = accepted_deltas(&server, tenant).await;
    let boundary = accepted_hour + chrono::TimeDelta::minutes(30);
    assert_eq!(
        recorded
            .iter()
            .map(|(at, bytes)| (*at < boundary, floor_hour(*at), *bytes))
            .collect::<Vec<_>>(),
        [(true, accepted_hour, BYTES), (false, accepted_hour, BYTES)],
        "each submission is recorded once, on its own side of 30 minutes past: {recorded:?}"
    );
    assert_eq!(published_rows(&server, tenant, &name).await, 6);

    server.shutdown().await.expect("the pod stops");
}

/// Summaries recorded late update the hours their rows were accepted in, and
/// a daily read sums exactly those hours by UTC day.
///
/// Three publications of rows accepted in earlier hours arrive one after the
/// other, as after a stalled projector or a recovered pod: two in hours of
/// yesterday and one in the last hour of the day before. Each adds to its
/// original hour, none lands in the hour it was recorded, and the daily read
/// combines yesterday's two hours into one bucket. The executed ingress and
/// storage sums open only the published partition files of the days their
/// range covers.
///
/// # Panics
/// Panics when a contribution cannot be recorded, a total lands in another
/// hour or day, a daily bucket is not the sum of its hours, or a range opens
/// a partition file outside its days.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_summaries_update_their_original_hours_and_days() {
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let usage = Usage::connect_with(&endpoint_client(
        &server,
        &tenant_key(&server, tenant).await,
    ))
    .await
    .expect("usage connects");
    let today = Utc::now()
        .duration_trunc(chrono::TimeDelta::days(1))
        .expect("the day truncates");
    let yesterday = today - chrono::TimeDelta::days(1);
    let before = yesterday - chrono::TimeDelta::days(1);
    let hour = chrono::TimeDelta::hours;
    // A day before the ranges, so storage has a file outside every one of them
    // even in the first hour of a UTC day, when today has no closed hour.
    server
        .backdate_storage_coverage_for_test(tenant, before - chrono::TimeDelta::days(1))
        .await
        .expect("storage history starts before the range");
    let direct = emitter(&server);
    for (at, bytes) in [
        (yesterday + hour(3), 40_u64),
        (yesterday + hour(20), 2),
        (before + hour(23), 5),
    ] {
        let summary = UsageSummary {
            meter_version: USAGE_METER_VERSION,
            entries: vec![UsageEntry {
                accepted_at_micros: at.timestamp_micros(),
                source: UsageSource::CustomData,
                bytes,
                rows: 1,
                objects: 0,
            }],
        };
        direct
            .emit(tenant, Uuid::now_v7(), &summary)
            .await
            .expect("the late summary emits directly");
        server
            .project_usage()
            .await
            .expect("the summary is recorded");
    }
    let buckets = |report: &UsageReport| {
        report
            .buckets
            .iter()
            .filter(|bucket| bucket.source == UsageSource::CustomData)
            .map(|bucket| (bucket.start, bucket.bytes, bucket.rows))
            .collect::<Vec<_>>()
    };
    let query = |granularity| UsageQuery {
        from: before,
        to: today,
        granularity,
    };
    let hourly = usage
        .read(&query(UsageGranularity::Hour))
        .await
        .expect("hours read");
    assert_eq!(
        buckets(&hourly),
        [
            (before + hour(23), 5, 1),
            (yesterday + hour(3), 40, 1),
            (yesterday + hour(20), 2, 1),
        ],
        "each late summary adds to its original hour"
    );
    let daily = usage
        .read(&query(UsageGranularity::Day))
        .await
        .expect("days read");
    assert_eq!(
        buckets(&daily),
        [(before, 5, 1), (yesterday, 42, 2)],
        "a day is the exact sum of its hours"
    );
    assert_eq!(custom(&daily), (47, 3));
    assert_eq!(daily.total_bytes, 47, "nothing else was accepted");

    server.flush_bifrost().await.expect("usage rows publish");
    let mut files = Vec::new();
    for table in ["usage_hourly", "storage_hourly"] {
        files.push(
            server
                .published_hot_files_for_test(tenant, BifrostNamespace::Audit.as_str(), table)
                .await
                .expect("published usage files are inspectable"),
        );
    }
    let reports = UsageReports::new(server.state().analytics());
    for (from, to) in [(yesterday, today), (before, today), (before, yesterday)] {
        let plans = reports
            .explain_report(tenant, from, to)
            .await
            .expect("the report's sums explain");
        for ((plan, files), sum) in plans.iter().zip(&files).zip(["ingress", "storage"]) {
            let executed = plan_text(plan, "Plan with Metrics");
            let opened: usize = executed
                .split("files_opened=")
                .nth(1)
                .and_then(|rest| rest.split(',').next())
                .and_then(|count| count.parse().ok())
                .expect("the scan reports the files it opened");
            let in_range = files
                .iter()
                .filter(|file| {
                    (from..to).contains(&file.promotion_record.partition.time.start_utc())
                })
                .count();
            assert!(
                0 < in_range && in_range < files.len(),
                "{from}..{to} selects some of the {} daily {sum} files",
                files.len()
            );
            assert_eq!(
                opened, in_range,
                "the {sum} sum over {from}..{to} opens only its days' partition files: {executed}"
            );
        }
    }

    server.shutdown().await.expect("the pod stops");
}

/// One usage read issues exactly two Oracle queries, whatever its range,
/// granularity, number of sources, or inventory size, with pricing
/// configured, which adds no Oracle query: the grouped sum over the usage
/// table and the storage-time sum over the published storage hours. A read
/// takes at most the two queries' cuts
/// however many tables the tenant holds, and a repeated read of unchanged
/// snapshots reads no metadata document again.
///
/// Each read is one HTTP request that lists no object, and adding 49
/// inventory objects adds fewer than 49 object HEADs: the scans read the
/// inventory's files, never each recorded object.
///
/// # Panics
/// Panics when the cluster cannot start, telemetry cannot be read, or a read
/// issues another number of queries, cuts, metadata reads, HTTP requests,
/// listings, or per-object HEADs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_issues_two_queries_whatever_its_range_sources_or_inventory() {
    // Without Forge no promotion publishes a snapshot behind the test's
    // back, so snapshots change only when the test writes.
    let mut spec = BifrostClusterSpec::one_mixed();
    for node in &mut spec.nodes {
        node.roles.retain(|role| {
            !matches!(
                role,
                BifrostRuntimeRole::ForgeCoordinator | BifrostRuntimeRole::ForgeWorker
            )
        });
    }
    let cluster = WyrdTestCluster::start_spec(spec)
        .await
        .expect("the cluster starts");
    let server = cluster.server(0).expect("the mixed node");
    let tenant = server.data_tenant_id();
    let client = endpoint_client(server, &tenant_key(server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    price(server, tenant).await;
    for name in ["usage_read_a", "usage_read_b", "usage_read_c"] {
        let table = register_named(server, tenant, name).await;
        append_batch(&client, &table, Uuid::now_v7(), &rows())
            .await
            .expect("the rows are accepted");
    }
    project_until(server, &usage, 3 * BYTES).await;

    let telemetry = cluster.telemetry();
    let probe = server.object_reads_for_test();
    let mut heads_by_inventory = Vec::new();
    for recorded in [1, 49] {
        record_objects(server, tenant, recorded, 100).await;
        server.flush_bifrost().await.expect("accepted rows publish");
        // A first read warms the node's metadata and manifest caches.
        read(&usage).await;
        let now = Utc::now();
        for (from, granularity) in [
            (now - chrono::TimeDelta::hours(1), UsageGranularity::Hour),
            (now - chrono::TimeDelta::days(30), UsageGranularity::Hour),
            (now - chrono::TimeDelta::days(366), UsageGranularity::Day),
        ] {
            let checkpoint = telemetry.checkpoint().expect("telemetry reads");
            reset_cut_reads_for_test();
            reset_metadata_reads_for_test();
            let (heads, listings) = (probe.heads(), probe.listings());
            usage
                .read(&UsageQuery {
                    from,
                    to: now,
                    granularity,
                })
                .await
                .expect("the tenant reads its usage");
            let delta = telemetry.delta_since(&checkpoint).expect("telemetry reads");
            let sum = |family: &str| -> f64 {
                delta
                    .metrics
                    .iter()
                    .filter(|sample| sample.family == family)
                    .map(|sample| sample.value)
                    .sum()
            };
            assert!(
                (sum("wyrd_http_requests_total") - 1.0).abs() < 0.5,
                "a read is one HTTP request"
            );
            assert_eq!(probe.listings(), listings, "a read lists no objects");
            heads_by_inventory.push((recorded, probe.heads() - heads));
            let queries = sum("oracle_query_profiles_total");
            assert!(
                (queries - 2.0).abs() < 0.5,
                "a {granularity:?} read from {from} issues two queries, not {queries}"
            );
            let cuts = reset_cut_reads_for_test();
            assert!(cuts <= 2, "a read takes at most two cuts, not {cuts}");
            assert_eq!(
                reset_metadata_reads_for_test(),
                0,
                "unchanged snapshots are read from the node's caches"
            );
        }
    }
    let most = |inventory: usize| {
        heads_by_inventory
            .iter()
            .filter(|(recorded, _)| *recorded == inventory)
            .map(|(_, heads)| *heads)
            .max()
            .unwrap_or_default()
    };
    assert!(
        most(49).saturating_sub(most(1)) < 49,
        "a read's object HEADs follow the inventory's files, never one per \
         recorded object: {heads_by_inventory:?}"
    );

    cluster.shutdown().await.expect("the cluster stops");
}

/// The background budget refresh measures a tenant's month of accepted
/// ingress exactly as its Usage report sums that month.
///
/// The tenant's rows are accepted and recorded; its administrator then
/// configures a monthly ingress budget over HTTP. The production refresh
/// worker measures the tenant under the new revision, and the month it
/// measured carries the same bytes the report returns for that UTC month.
///
/// # Panics
/// Panics when the pod cannot start, a write or read fails, the refresh
/// never publishes a measurement of the revision, or the two months differ.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_budget_refresh_measures_the_reports_month_of_ingress() {
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let table = register(&server, tenant).await;
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    append_batch(&client, &table, Uuid::now_v7(), &rows())
        .await
        .expect("the rows are accepted");
    project_until(&server, &usage, BYTES).await;

    let operator = server.operator_pool();
    let policies = &server.state().tenant_policies;
    let before = policies
        .budgets(&operator, tenant)
        .await
        .expect("budgets read")
        .expect("the tenant exists");
    let wyrd_testing::Bootstrap::User { jwt, .. } = server
        .bootstrap_user("usage-budget-admin", &["admin"])
        .await
        .expect("the administrator bootstraps")
    else {
        panic!("user bootstrap returned a non-user principal");
    };
    let response = server
        .oneshot_authenticated(
            &jwt,
            axum::http::Request::builder()
                .method(axum::http::Method::PUT)
                .uri("/v1/tenants/test-tenant-1/tenant/policy/resources")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({
                        "expected_revision": before.revision,
                        "resources": { "bifrost_ingress": {
                            "period": "calendar_month_utc", "bytes": 1_000_000_000_u64,
                        } },
                    })
                    .to_string(),
                ))
                .expect("the policy request builds"),
        )
        .await
        .expect("the policy request responds");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("the policy body reads");
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    let revision = serde_json::from_slice::<serde_json::Value>(&body).expect("the policy is JSON")
        ["revision"]
        .clone();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let measured = loop {
        let budgets = policies
            .budgets(&operator, tenant)
            .await
            .expect("budgets read")
            .expect("the tenant exists");
        if serde_json::json!(budgets.revision) == revision
            && let Some(month) = budgets
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.ingress_month.clone())
        {
            break month;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the refresh worker measures the tenant under its new revision"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let report = usage
        .read(&UsageQuery {
            from: measured.from,
            to: measured.to,
            granularity: UsageGranularity::Day,
        })
        .await
        .expect("the tenant reads its month");
    assert!(custom(&report).0 >= BYTES, "the month holds the rows");
    assert_eq!(
        measured.bytes, report.total_bytes,
        "the budget and the report measure the month alike"
    );

    server.shutdown().await.expect("the pod stops");
}

/// Real-time `bifrost_ingress` budget totals update right after Scribe
/// acceptance and the periodic Postgres sync, before any memtable seal or
/// `bifrost.system.usage_hourly` emission.
///
/// # Panics
/// Panics when the server, append, sync, or measurement fails or reports the
/// wrong byte count.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ingress_budget_updates_before_memtable_seal() {
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let table = register(&server, tenant).await;
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    let now = Utc::now();
    let day_start = wyrd_spec::accounting::AccountingPeriod::CalendarDayUtc
        .bounds(now)
        .expect("day bounds")
        .0;
    let month_start = wyrd_spec::accounting::AccountingPeriod::CalendarMonthUtc
        .bounds(now)
        .expect("month bounds")
        .0;
    server
        .state()
        .tenant_policies
        .ingress_budget()
        .sync_once(&server.operator_pool(), None, None)
        .await
        .expect("initial ingress budget sync succeeds");
    let before_totals = wyrd_sql::queries::tenant_policies::read_tenant_ingress_budget_totals(
        &server.operator_pool(),
        tenant,
        day_start,
        month_start,
    )
    .await
    .expect("initial ingress budget totals read");
    let (day_before, month_before) = (before_totals.day_bytes, before_totals.month_bytes);

    let batch_id = Uuid::now_v7();
    append_batch(&client, &table, batch_id, &rows())
        .await
        .expect("the rows are accepted");
    // A retried batch must not double-count in the real-time budget counter.
    append_batch(&client, &table, batch_id, &rows())
        .await
        .expect("the retried batch is absorbed");

    // Before flushing Bifrost, `usage_hourly` has not received the generation
    // yet, but syncing `IngressBudgetTracker` makes the accepted bytes
    // immediately visible to `wyrd.tenant_ingress_budget_usage`.
    let before = read(&usage).await;
    assert_eq!(
        custom(&before),
        (0, 0),
        "usage_hourly is empty before memtable seal"
    );
    server
        .state()
        .tenant_policies
        .ingress_budget()
        .sync_once(&server.operator_pool(), None, None)
        .await
        .expect("ingress budget sync succeeds");
    let after_totals = wyrd_sql::queries::tenant_policies::read_tenant_ingress_budget_totals(
        &server.operator_pool(),
        tenant,
        day_start,
        month_start,
    )
    .await
    .expect("ingress budget totals read");
    let (day_bytes, month_bytes) = (after_totals.day_bytes, after_totals.month_bytes);
    assert!(
        after_totals.day_measured_at.is_some() && after_totals.month_measured_at.is_some(),
        "synced ingress budget rows must report real measurement timestamps"
    );
    assert!(
        day_bytes >= day_before + BYTES,
        "day ingress budget reflects accepted rows before seal: before={day_before}, after={day_bytes}"
    );
    assert!(
        month_bytes >= month_before + BYTES,
        "month ingress budget reflects accepted rows before seal: before={month_before}, after={month_bytes}"
    );
    assert_eq!(
        day_bytes, month_bytes,
        "fresh tenant day and month ingress budget totals agree"
    );

    server.shutdown().await.expect("the pod stops");
}

/// The hourly `StorageReconciler` reconciles standalone object storage
/// directly from physical prefix listings, healing creates and deletes that
/// bypassed `RecordedObjectStore`.
///
/// # Panics
/// Panics when writing, deleting, reconciling, or reading storage totals fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn storage_reconciler_heals_unrecorded_standalone_creates_and_deletes() {
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    let wyrd_storage::settings::BackendConfig::Local { root } =
        server.state().storage.backend_config()
    else {
        panic!("test server must use local storage backend");
    };
    let path = root.join(format!("{tenant}/rum/app/unrecorded.map"));
    std::fs::create_dir_all(path.parent().expect("parent dir")).expect("creates parent dir");
    std::fs::write(&path, b"1234567890").expect("raw standalone write succeeds");

    wyrd_server_registry::storage::reconciler::StorageReconciler::new(
        server.state().registry().clone(),
        server.operator_pool(),
    )
    .tick()
    .await;
    server
        .flush_bifrost()
        .await
        .expect("storage_hourly flushes");
    let after_create = read(&usage).await;
    assert_eq!(
        standalone(&after_create),
        10,
        "reconciler heals unrecorded standalone create"
    );

    std::fs::remove_file(&path).expect("raw standalone delete succeeds");
    wyrd_server_registry::storage::reconciler::StorageReconciler::new(
        server.state().registry().clone(),
        server.operator_pool(),
    )
    .tick()
    .await;
    let after_delete = read(&usage).await;
    assert_eq!(
        standalone(&after_delete),
        0,
        "reconciler heals unrecorded standalone delete"
    );

    server.shutdown().await.expect("the pod stops");
}

/// Unsealed accepted ingress on replica 0 triggers an explicit Reject budget
/// refusal on replica 1 within the normal background sync + policy refresh
/// window (without manual sync, injected snapshot, or forced seal), while
/// another tenant remains unaffected; stopping source sync beyond 5 minutes
/// expires admission to `NotMeasured` with staleness accounting, and a fresh
/// sync restores enforcement while retaining stopped-process usage.
///
/// # Panics
/// Panics when cluster setup, normal sync enforcement, tenant isolation, or
/// staleness expiry/restoration fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ingress_budget_normal_sync_rejects_across_replicas_and_expires_on_sync_outage() {
    let cluster = WyrdTestCluster::start_spec(BifrostClusterSpec::two_mixed())
        .await
        .expect("two-replica cluster starts");
    let pod_a = cluster.server(0).expect("pod 0");
    let pod_b = cluster.server(1).expect("pod 1");
    let tenant_a = pod_a
        .seed_tenant("budget-reject")
        .await
        .expect("first tenant creates");
    let tenant_b = pod_a
        .seed_tenant("budget-other")
        .await
        .expect("second tenant creates");

    let table_a = register(pod_a, tenant_a).await;
    let table_b = register(pod_a, tenant_b).await;
    let key_a = tenant_key(pod_a, tenant_a).await;
    let key_b = tenant_key(pod_a, tenant_b).await;
    let client_a_pod0 = endpoint_client(pod_a, &key_a);
    let client_a_pod1 = endpoint_client(pod_b, &key_a);
    let client_b_pod1 = endpoint_client(pod_b, &key_b);

    // Step 1: Accept one under-limit batch on pod 0 plus its exact retry
    // (must count once), then configure an explicit Reject daily ingress
    // budget above the observed warmed total (`warm_bytes + BYTES / 2`) so
    // both replicas hold a warmed under-limit `Within` snapshot whose next
    // 60s refresh is far away.
    let operator = pod_a.operator_pool();
    let warm_batch_id = Uuid::now_v7();
    append_batch(&client_a_pod0, &table_a, warm_batch_id, &rows())
        .await
        .expect("initial under-limit batch accepted on pod 0");
    append_batch(&client_a_pod0, &table_a, warm_batch_id, &rows())
        .await
        .expect("exact retry absorbed on pod 0");

    let warm_sync_deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    let warm_bytes = loop {
        let now = Utc::now();
        let day_start = AccountingPeriod::CalendarDayUtc
            .bounds(now)
            .expect("day bounds")
            .0;
        let month_start = AccountingPeriod::CalendarMonthUtc
            .bounds(now)
            .expect("month bounds")
            .0;
        let totals = tenant_policies::read_tenant_ingress_budget_totals(
            &operator,
            tenant_a,
            day_start,
            month_start,
        )
        .await
        .expect("totals read");
        if totals.day_bytes >= BYTES {
            break totals.day_bytes;
        }
        assert!(
            tokio::time::Instant::now() < warm_sync_deadline,
            "pod 0 did not sync initial batch within normal sync interval"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };

    let limit_bytes = warm_bytes + (BYTES / 2);
    let mut conn = pod_a
        .state()
        .registry_tenant_conn(tenant_a)
        .await
        .expect("tenant conn opens");
    let current_rev: Uuid =
        sqlx::query_scalar("SELECT revision FROM wyrd.tenant_policies WHERE data_tenant_id = $1")
            .bind(tenant_a.as_uuid())
            .fetch_one(&mut **conn.transaction())
            .await
            .expect("policy revision reads");
    let rules = wyrd_spec::tenant_policy::TenantResourcePolicyV1 {
        bifrost_ingress: Some(wyrd_spec::tenant_policy::IngressBudget {
            period: AccountingPeriod::CalendarDayUtc,
            bytes: std::num::NonZeroU64::new(limit_bytes).expect("non-zero limit"),
            on_exhaustion: wyrd_spec::accounting::BudgetExhaustionAction::Reject,
        }),
        ..wyrd_spec::tenant_policy::TenantResourcePolicyV1::default()
    };
    tenant_policies::write_resources(
        &mut conn,
        tenant_a,
        current_rev,
        tenant_policies::ResourceWrite::Tenant(&rules),
    )
    .await
    .expect("reject budget writes");
    conn.commit().await.expect("policy write commits");

    let warm_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let a_cached = pod_a
            .state()
            .tenant_policies
            .budgets(&operator, tenant_a)
            .await
            .expect("pod 0 budgets read")
            .and_then(|b| {
                b.snapshot
                    .as_ref()
                    .and_then(|s| s.ingress_day.as_ref().map(|d| d.bytes))
            });
        let b_cached = pod_b
            .state()
            .tenant_policies
            .budgets(&operator, tenant_a)
            .await
            .expect("pod 1 budgets read")
            .and_then(|b| {
                b.snapshot
                    .as_ref()
                    .and_then(|s| s.ingress_day.as_ref().map(|d| d.bytes))
            });
        if a_cached == Some(warm_bytes) && b_cached == Some(warm_bytes) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < warm_deadline,
            "replicas did not warm under-limit snapshot: expected {warm_bytes}, got a={a_cached:?} b={b_cached:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    pod_a
        .state()
        .tenant_policies
        .admit(
            Some(&operator),
            tenant_a,
            &[wyrd_spec::tenant_policy::BudgetedResource::BifrostIngress],
        )
        .await
        .expect("pod 0 admits from warmed under-limit snapshot");
    pod_b
        .state()
        .tenant_policies
        .admit(
            Some(&operator),
            tenant_a,
            &[wyrd_spec::tenant_policy::BudgetedResource::BifrostIngress],
        )
        .await
        .expect("pod 1 admits from warmed under-limit snapshot");

    // Step 2: Accept ONE threshold-crossing unsealed batch on pod 0 plus its
    // exact retry (total = 2 * BYTES > limit_bytes). Do NOT flush Bifrost,
    // call sync_once, or inject snapshots. Measure cross-replica refusal from
    // the threshold crossing with zero Oracle queries.
    let oracle_checkpoint = cluster
        .telemetry()
        .checkpoint()
        .expect("telemetry checkpoint");
    let crossed_at = tokio::time::Instant::now();
    let cross_batch_id = Uuid::now_v7();
    append_batch(&client_a_pod0, &table_a, cross_batch_id, &rows())
        .await
        .expect("threshold-crossing batch accepted on pod 0");
    append_batch(&client_a_pod0, &table_a, cross_batch_id, &rows())
        .await
        .expect("threshold-crossing exact retry absorbed on pod 0");

    // Poll pod 1's cached admission (zero extra accepted batches, zero SQL on hit)
    // and assert refusal arrives within one sync interval (<= 10 seconds).
    let reject_deadline = crossed_at + Duration::from_secs(10);
    loop {
        if pod_b
            .state()
            .tenant_policies
            .admit(
                Some(&operator),
                tenant_a,
                &[wyrd_spec::tenant_policy::BudgetedResource::BifrostIngress],
            )
            .await
            .is_err()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < reject_deadline,
            "pod 1 did not enforce tenant A Reject budget within <= 10s (elapsed={:?})",
            crossed_at.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        crossed_at.elapsed() <= Duration::from_secs(10),
        "cross-replica rejection exceeded 10s bound: {:?}",
        crossed_at.elapsed()
    );

    // Verify public ingest on pod 1 returns the exact typed ResourceBudgetViolation
    // naming the exhausted daily bifrost_ingress budget, with zero Oracle budget scans.
    let err = append_batch(&client_a_pod1, &table_a, Uuid::now_v7(), &rows())
        .await
        .expect_err("pod 1 refuses covered ingest once budget is crossed");
    match &err {
        wyrd_spec::error::WyrdError::ResourceBudgetExceeded { details, .. } => {
            let violations: Vec<wyrd_spec::tenant_policy::ResourceBudgetViolation> =
                serde_json::from_value(
                    details
                        .get("violations")
                        .cloned()
                        .expect("ResourceBudgetExceeded includes violations"),
                )
                .expect("violations decode as ResourceBudgetViolation");
            assert!(
                violations.iter().any(|v| {
                    v.resource == wyrd_spec::tenant_policy::BudgetedResource::BifrostIngress
                        && v.origin == wyrd_spec::tenant_policy::BudgetOrigin::Tenant
                        && v.period == Some(AccountingPeriod::CalendarDayUtc)
                        && v.limit_bytes == limit_bytes
                        && v.used_bytes >= warm_bytes + BYTES
                }),
                "expected exact typed bifrost_ingress violation (used>={}, limit={limit_bytes}), got {violations:?}",
                warm_bytes + BYTES
            );
        }
        other => panic!("expected WyrdError::ResourceBudgetExceeded on pod 1, got {other:?}"),
    }
    let oracle_delta: f64 = cluster
        .telemetry()
        .delta_since(&oracle_checkpoint)
        .expect("telemetry delta")
        .metrics
        .iter()
        .filter(|sample| sample.family == "oracle_query_profiles_total")
        .map(|sample| sample.value)
        .sum();
    assert_eq!(
        oracle_delta, 0.0,
        "budget sync/refresh/admission must not run Oracle queries"
    );
    append_batch(&client_b_pod1, &table_b, Uuid::now_v7(), &rows())
        .await
        .expect("tenant B remains unaffected on pod 1");

    // Verify real freshness & staleness expiry when source sync stops beyond 5 minutes
    // while SQL and policy snapshot refresh continue, and stopped-process rows remain retained.
    let stopped_server_id = Uuid::now_v7();
    let now = Utc::now();
    let day_start = AccountingPeriod::CalendarDayUtc
        .bounds(now)
        .expect("day bounds")
        .0;
    let month_start = AccountingPeriod::CalendarMonthUtc
        .bounds(now)
        .expect("month bounds")
        .0;
    // Simulate a stopped process's retained row and backdate all rows for tenant_a > 5 minutes.
    tenant_policies::sync_tenant_ingress_budget_usage(
        &operator,
        stopped_server_id,
        &[
            tenant_policies::IngressBudgetWrite {
                data_tenant_id: tenant_a.as_uuid(),
                period_kind: "calendar_day_utc",
                period_start: day_start,
                bytes: i64::try_from(BYTES).unwrap_or(i64::MAX),
            },
            tenant_policies::IngressBudgetWrite {
                data_tenant_id: tenant_a.as_uuid(),
                period_kind: "calendar_month_utc",
                period_start: month_start,
                bytes: i64::try_from(BYTES).unwrap_or(i64::MAX),
            },
        ],
        day_start,
        month_start,
    )
    .await
    .expect("stopped pod row writes");
    sqlx::query(
        "UPDATE wyrd.tenant_ingress_budget_usage
            SET updated_at = statement_timestamp() - interval '6 minutes'
          WHERE data_tenant_id = $1",
    )
    .bind(tenant_a.as_uuid())
    .execute(operator.pool())
    .await
    .expect("backdates ingress sync rows");

    let reports = UsageReports::new(pod_b.state().analytics());
    let stale_snapshot = reports
        .measure(
            tenant_a,
            wyrd_spec::ids::TenantPolicyRevisionId::new(Uuid::now_v7()).expect("rev"),
            true,
            false,
        )
        .await
        .expect("stale snapshot reads");
    let stale_day = stale_snapshot
        .ingress_day
        .as_ref()
        .expect("day slot present");
    assert!(
        stale_day.bytes >= warm_bytes + 2 * BYTES,
        "stopped-process usage stays retained alongside pod 0's batches: {}",
        stale_day.bytes
    );
    assert!(
        Utc::now().signed_duration_since(stale_day.measured_at) > chrono::TimeDelta::minutes(5),
        "policy refresh must preserve real updated_at instead of Utc::now(): {:?}",
        stale_day.measured_at
    );

    // Admission sees NotMeasured and increments staleness accounting on the stale snapshot.
    let stale_budgets = wyrd_server_auth::tenant_policy::TenantBudgets {
        revision: wyrd_spec::ids::TenantPolicyRevisionId::new(Uuid::now_v7()).expect("rev"),
        tenant: rules.clone(),
        operator: wyrd_spec::tenant_policy::TenantResourcePolicyV1::default(),
        plan: wyrd_spec::tenant_policy::TenantResourcePolicyV1::default(),
        snapshot: Some(stale_snapshot),
        cycle: None,
        over_seat_limit: false,
        loaded_at: std::time::Instant::now(),
    };
    assert_eq!(
        stale_budgets.decide(
            wyrd_spec::tenant_policy::BudgetedResource::BifrostIngress,
            Utc::now()
        ),
        wyrd_server_auth::tenant_policy::BudgetDecision::NotMeasured,
        "stale ingress snapshot (>5 min) must expire to NotMeasured"
    );

    // Fresh sync from a live pod restores freshness and enforcement while retaining the stopped pod's bytes.
    pod_a
        .state()
        .tenant_policies
        .ingress_budget()
        .sync_once(&operator, None, None)
        .await
        .expect("fresh sync succeeds");
    let fresh_snapshot = reports
        .measure(
            tenant_a,
            wyrd_spec::ids::TenantPolicyRevisionId::new(Uuid::now_v7()).expect("rev"),
            true,
            false,
        )
        .await
        .expect("fresh snapshot reads");
    let fresh_day = fresh_snapshot
        .ingress_day
        .as_ref()
        .expect("fresh day slot present");
    assert!(
        fresh_day.bytes >= 2 * BYTES,
        "stopped-process bytes remain summed after live sync: {}",
        fresh_day.bytes
    );
    assert!(
        Utc::now().signed_duration_since(fresh_day.measured_at) < chrono::TimeDelta::minutes(1),
        "fresh sync restores recent measured_at: {:?}",
        fresh_day.measured_at
    );
    let fresh_budgets = wyrd_server_auth::tenant_policy::TenantBudgets {
        revision: wyrd_spec::ids::TenantPolicyRevisionId::new(Uuid::now_v7()).expect("rev"),
        tenant: rules,
        operator: wyrd_spec::tenant_policy::TenantResourcePolicyV1::default(),
        plan: wyrd_spec::tenant_policy::TenantResourcePolicyV1::default(),
        snapshot: Some(fresh_snapshot),
        cycle: None,
        over_seat_limit: false,
        loaded_at: std::time::Instant::now(),
    };
    assert_eq!(
        fresh_budgets.decide(
            wyrd_spec::tenant_policy::BudgetedResource::BifrostIngress,
            Utc::now()
        ),
        wyrd_server_auth::tenant_policy::BudgetDecision::Rejected,
        "fresh sync restores Reject enforcement"
    );

    cluster.shutdown().await.expect("cluster stops");
}

/// Emitter wrapper that makes `usage_hourly` unavailable before ACK for one
/// tenant while letting another tenant's usage deliveries succeed normally.
struct TenantFaultingUsageEmitter {
    blocked: DataTenantId,
    blocked_attempts: std::sync::atomic::AtomicUsize,
    delivered_other: Arc<std::sync::atomic::AtomicUsize>,
    inner: Arc<ScribeUsageEmitter>,
}

#[async_trait::async_trait]
impl bifrost_oracle::usage::UsageEmitter for TenantFaultingUsageEmitter {
    async fn emit(
        &self,
        tenant: DataTenantId,
        delivery_id: Uuid,
        summary: &UsageSummary,
    ) -> Result<(), String> {
        if tenant == self.blocked {
            self.blocked_attempts
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            return Err("simulated usage_hourly outage before ACK".to_owned());
        }
        let res = self.inner.emit(tenant, delivery_id, summary).await;
        if res.is_ok() {
            self.delivered_other
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        res
    }
}

/// Pending accepted usage from before a UTC day boundary keeps that closed
/// period provisional even when staged after midnight; making `usage_hourly`
/// unavailable before ACK leaves staging unretired while another tenant
/// continues, and restarting restores exact once-only totals and finality.
///
/// # Panics
/// Panics when boundary watermark, outage retention, tenant isolation, or
/// post-restart once-only finality fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_usage_keeps_boundary_period_provisional_and_recovers_from_usage_outage() {
    let data_root = tempfile::tempdir().expect("durable Bifrost data root");
    let builder =
        || WyrdTestServer::builder().with_durable_bifrost_data_root(data_root.path().to_path_buf());
    let server = builder().start_bound().await.expect("pod starts");
    let tenant_a = server.data_tenant_id();
    let tenant_b = server
        .seed_tenant("usage-outage-other")
        .await
        .expect("tenant B creates");
    let table_a = register_named(&server, tenant_a, &unique_table("boundary_a")).await;
    let table_b = register_named(&server, tenant_b, &unique_table("boundary_b")).await;
    let key_a = tenant_key(&server, tenant_a).await;
    let key_b = tenant_key(&server, tenant_b).await;
    let client_a = endpoint_client(&server, &key_a);
    let client_b = endpoint_client(&server, &key_b);
    let usage_a = Usage::connect_with(&client_a)
        .await
        .expect("usage A connects");
    let usage_b = Usage::connect_with(&client_b)
        .await
        .expect("usage B connects");

    // Compute yesterday's UTC day bounds and shift Scribe's clock to 23:59 yesterday.
    let today_start = AccountingPeriod::CalendarDayUtc
        .bounds(Utc::now())
        .expect("today bounds")
        .0;
    let yesterday_start = today_start - chrono::TimeDelta::days(1);
    let yesterday_last_hour = today_start - chrono::TimeDelta::hours(1);
    let shift_back = Utc::now()
        .signed_duration_since(today_start - chrono::TimeDelta::minutes(1))
        .to_std()
        .expect("positive shift back");

    let scribe = server.bifrost_scribe().expect("pod owns Scribe");
    // Accept rows at 23:59 yesterday, then restore clock to today (after midnight) BEFORE staging.
    scribe.shift_receipt_clock_back_for_test(shift_back);
    append_batch(&client_a, &table_a, Uuid::now_v7(), &rows())
        .await
        .expect("boundary rows accepted");
    scribe.shift_receipt_clock_for_test(Duration::ZERO);

    // While unsealed in memtable, watermark must reflect yesterday's 23:00 hour (not now - seal_max_age).
    let wm_memtable = scribe
        .oldest_unemitted_usage_at()
        .expect("memtable watermark present");
    assert!(
        wm_memtable < today_start,
        "memtable watermark must be before midnight: {wm_memtable:?} vs {today_start:?}"
    );

    // Stage AFTER midnight so `ready_at > today_start`, yet pending usage is from 23:00 yesterday.
    scribe
        .flush_writable_for_test()
        .await
        .expect("writable freezes");
    await_persistence_drained(&scribe).await;
    let wm_staged = scribe
        .oldest_unemitted_usage_at()
        .expect("staged watermark present");
    assert_eq!(
        wm_staged, wm_memtable,
        "the staged watermark is the acceptance instant, not post-midnight ready_at"
    );
    assert!(
        wm_staged >= yesterday_last_hour,
        "accepted at 23:59: {wm_staged:?}"
    );

    // Sync watermark to vala.cluster_nodes and verify yesterday's closed report stays provisional.
    let node_id = scribe.node_id_uuid();
    let operator = server.operator_pool();
    server
        .state()
        .tenant_policies
        .ingress_budget()
        .sync_once(&operator, Some(&operator), Some((node_id, &scribe)))
        .await
        .expect("watermark syncs");
    let before_report = usage_a
        .read(&UsageQuery {
            from: yesterday_start,
            to: today_start,
            granularity: UsageGranularity::Day,
        })
        .await
        .expect("yesterday report reads");
    assert!(
        before_report.provisional,
        "closed yesterday period must remain provisional while 23:59 usage is pending"
    );

    // Make `usage_hourly` unavailable before ACK for tenant A while tenant B succeeds normally.
    let delivered_other = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let faulting_emitter = Arc::new(TenantFaultingUsageEmitter {
        blocked: tenant_a,
        blocked_attempts: std::sync::atomic::AtomicUsize::default(),
        delivered_other: Arc::clone(&delivered_other),
        inner: Arc::new(ScribeUsageEmitter::new(
            server.state().bifrost.scribe_outbox().clone(),
        )),
    });
    scribe.set_usage_emitter(faulting_emitter.clone());

    append_batch(&client_b, &table_b, Uuid::now_v7(), &rows())
        .await
        .expect("tenant B batch accepted during tenant A usage outage");
    scribe
        .flush_writable_for_test()
        .await
        .expect("tenant B writable freezes");
    await_persistence_drained(&scribe).await;
    // Flushing drives both claims concurrently: tenant A hits the usage_hourly
    // outage before ACK and stays unretired while tenant B's usage succeeds.
    let flush_result = server.flush_bifrost().await;
    assert!(
        flush_result.is_err(),
        "flush must surface tenant A usage_hourly outage before ACK"
    );
    let blocked = faulting_emitter
        .blocked_attempts
        .load(std::sync::atomic::Ordering::Acquire);
    let delivered = delivered_other.load(std::sync::atomic::Ordering::Acquire);
    drop(faulting_emitter);
    assert!(
        scribe
            .oldest_unemitted_usage_at()
            .is_some_and(|wm| wm <= wm_staged),
        "tenant A's unretired staged member keeps watermark pinned before midnight"
    );
    let report_b = read(&usage_b).await;
    drop(scribe);

    // Restart on the retained data root (normal ScribeUsageEmitter restored):
    // unretired staged member replays exact once-only usage and clears the watermark.
    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("pod restarts on retained data root");
    let usage_a = Usage::connect_with(&endpoint_client(&server, &key_a))
        .await
        .expect("usage A reconnects");
    server
        .flush_bifrost()
        .await
        .expect("restored pod publishes and emits usage cleanly");
    server
        .flush_bifrost()
        .await
        .expect("emitted usage_hourly rows flush to Oracle");
    let scribe = server.bifrost_scribe().expect("restarted pod owns Scribe");
    assert_eq!(
        scribe.oldest_unemitted_usage_at(),
        None,
        "watermark clears once all staged usage is ACKed and retired"
    );
    let node_id = scribe.node_id_uuid();
    let operator = server.operator_pool();
    server
        .state()
        .tenant_policies
        .ingress_budget()
        .sync_once(&operator, Some(&operator), Some((node_id, &scribe)))
        .await
        .expect("cleared watermark syncs");

    let after_report = usage_a
        .read(&UsageQuery {
            from: yesterday_start,
            to: today_start,
            granularity: UsageGranularity::Day,
        })
        .await
        .expect("yesterday report reads after recovery");
    assert_eq!(
        custom(&after_report),
        (BYTES, 3),
        "restored boundary usage counted exactly once in yesterday's period"
    );
    assert_eq!(
        after_report.freshness.pending_summaries, 0,
        "no pending usage summaries remain after recovery"
    );

    let recovered_b = Usage::connect_with(&endpoint_client(&server, &key_b))
        .await
        .expect("B reconnects");
    let final_b = read(&recovered_b).await;
    assert_eq!(
        custom(&final_b),
        (BYTES, 3),
        "B remains counted once after restart"
    );
    assert!(blocked > 0, "the injected tenant A fault never fired");
    assert!(
        delivered > 0,
        "no tenant B acknowledgement during A outage, report {:?}",
        custom(&report_b)
    );
    assert_eq!(
        custom(&report_b),
        (BYTES, 3),
        "B must remain visible during A outage"
    );

    server.shutdown().await.expect("pod stops");
}

/// One GiB.
const GIB: u64 = 1 << 30;

/// Microseconds one stored byte accrues over a full UTC hour.
const HOUR_MICROS: u128 = 3_600_000_000;

/// The start of the UTC month `at` falls in.
///
/// # Panics
/// Panics when the month is out of range.
fn month_start_of(at: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
    let (start, _) = AccountingPeriod::CalendarMonthUtc
        .bounds(at)
        .expect("the month is in range");
    start
}

/// The UTC hour `at` falls in.
///
/// # Panics
/// Panics when `at` is out of range.
fn floor_hour(at: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
    at.duration_trunc(chrono::TimeDelta::hours(1))
        .expect("the hour truncates")
}

/// A new File path of `tenant`.
///
/// # Panics
/// Panics when the fixture digest is not canonical.
fn file_path(tenant: DataTenantId) -> tenant_path::ValidatedPath {
    tenant_path::evidence(
        tenant,
        &Sha256Hex::new(&"cd".repeat(32)).expect("a canonical digest"),
        &UploadId::from_uuid(Uuid::now_v7()),
    )
}

/// Records that `path` reached `state` with `size` bytes at `at`, as a
/// storage writer whose record of that effect arrives only now.
///
/// # Panics
/// Panics when the inventory does not acknowledge the fact.
async fn effect(
    server: &WyrdTestServer,
    path: &tenant_path::ValidatedPath,
    state: ObjectState,
    size: u64,
    at: chrono::DateTime<Utc>,
) {
    let detail = ObjectDetail {
        time: EffectTime::At(at),
        ..ObjectDetail::default()
    };
    server
        .record_object_for_test(path, state, size, detail)
        .await
        .expect("the effect records");
}

/// Reports coverage and runs one hourly storage pass.
///
/// # Panics
/// Panics when the report fails or a tenant is not reconciled.
async fn meter(server: &WyrdTestServer) {
    let reconciled = server.meter_storage().await.expect("storage meters");
    assert!(reconciled > 0, "the pass reconciles the tenants");
}

/// `usage`'s report over `[from, to)` by day, or by hour within a day.
///
/// # Panics
/// Panics when the read fails.
async fn over(
    usage: &Usage,
    from: chrono::DateTime<Utc>,
    to: chrono::DateTime<Utc>,
) -> UsageReport {
    usage
        .read(&UsageQuery {
            from,
            to,
            granularity: if to - from < chrono::TimeDelta::days(1) {
                UsageGranularity::Hour
            } else {
                UsageGranularity::Day
            },
        })
        .await
        .expect("the tenant reads its usage")
}

/// `report`'s standalone byte-microseconds, `None` unless every due hour of
/// its range is proven.
///
/// # Panics
/// Panics when the measure is not an integer.
fn storage_time(report: &UsageReport) -> Option<u128> {
    let period = &report.storage_period;
    period.complete.then(|| {
        period
            .standalone_byte_microseconds
            .as_str()
            .parse()
            .expect("an integer measure")
    })
}

/// A newly created object occupies capacity now and cannot be charged to yesterday.
///
/// # Panics
/// Panics if the SDK misses current capacity or the worker backdates the object.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn console_capacity_is_not_history() {
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    let to = floor_hour(Utc::now());
    let from = to - chrono::TimeDelta::hours(1);
    server
        .state()
        .storage
        .put_object_acked(&file_path(tenant), vec![1; 100], ObjectDetail::default())
        .await
        .expect("write")
        .wait(Duration::from_secs(10))
        .await
        .expect("confirmed");
    server
        .backdate_storage_coverage_for_test(tenant, from)
        .await
        .expect("the closed hour is covered");
    meter(&server).await;
    let report = over(&usage, from, to).await;
    assert_eq!(standalone(&report), 100);
    assert_eq!(
        storage_time(&report),
        Some(0),
        "no part of this object's lifetime intersects the requested hour"
    );
    server.shutdown().await.expect("server shuts down");
}

/// Charge the two confirmed sizes only during their respective lifetimes.
///
/// The object is written, replaced and deleted through the server's storage;
/// metering its hour twice publishes the same measure.
///
/// # Panics
/// Panics if a write fails, capacity survives deletion or byte-time falls outside the observed bounds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn console_storage_lifetime() {
    let server = WyrdTestServer::start_bound().await.expect("server starts");
    let tenant = server.data_tenant_id();
    let usage = Usage::connect_with(&endpoint_client(
        &server,
        &tenant_key(&server, tenant).await,
    ))
    .await
    .expect("usage connects");
    let path = file_path(tenant);
    let storage = &server.state().storage;
    let from = floor_hour(Utc::now());
    let mut bounds = Vec::new();
    for size in [100, 40] {
        let start = Utc::now();
        storage
            .put_object_acked(&path, vec![1; size], ObjectDetail::default())
            .await
            .expect("write")
            .wait(Duration::from_secs(10))
            .await
            .expect("confirmed");
        bounds.push((start.timestamp_micros(), Utc::now().timestamp_micros()));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let deleting = Utc::now().timestamp_micros();
    storage.delete_object(&path).await.expect("delete");
    let end = Utc::now();
    let [(created, confirmed), (replacing, replaced)] = bounds[..] else {
        panic!("two writes")
    };
    let minimum = u128::try_from(100 * (replacing - confirmed) + 40 * (deleting - replaced))
        .expect("a positive measure");
    let maximum =
        u128::try_from(100 * (replaced - created) + 40 * (end.timestamp_micros() - replacing))
            .expect("a positive measure");
    assert!(minimum > 0);
    server
        .settle_bifrost_outbox()
        .await
        .expect("the delete is recorded");
    let to = floor_hour(end) + chrono::TimeDelta::hours(1);
    server
        .backdate_storage_coverage_for_test(tenant, from)
        .await
        .expect("the hour is covered from its start");
    server
        .close_storage_hour_for_test(to)
        .await
        .expect("the hour closes");
    let mut measured = Vec::new();
    for _ in 0..2 {
        meter(&server).await;
        let report = over(&usage, from, to).await;
        assert_eq!(standalone(&report), 0);
        let actual = storage_time(&report).expect("the hour is proven");
        assert!(
            (minimum..=maximum).contains(&actual),
            "{actual} outside {minimum}..={maximum}"
        );
        measured.push(actual);
    }
    assert_eq!(measured[0], measured[1], "a second pass changes nothing");
    server.shutdown().await.expect("shutdown");
}

/// Storage time of a whole month is charged from exact object lifetimes, and
/// only while every hour of it is proven.
///
/// 60 GiB held for one minute is one GiB-hour. The rate is one cent per
/// GiB-hour of the month under test, which is $7.20 per GiB-month when it
/// has 30 days. The idle workspace beside it is a measured zero. A fact that
/// arrives after the month was published withdraws the charge until every
/// later hour is measured again, then replaces it; two effects no order can
/// be proven for withhold it, while the other workspace keeps its total.
///
/// # Panics
/// Panics when a measure or charge differs, a correction is charged before
/// it is whole, or one workspace's facts reach the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn storage_minutes_are_charged_exactly_corrected_whole_or_withheld() {
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let idle = server
        .seed_tenant(&unique_table("storage_idle"))
        .await
        .expect("an idle workspace is seeded");
    let period = AccountingPeriod::CalendarMonthUtc;
    let (this_month, _) = period.bounds(Utc::now()).expect("this month");
    let (from, to) = period
        .bounds(this_month - chrono::TimeDelta::hours(1))
        .expect("last month");
    let cents = 24 * (to - from).num_days();
    let spec = serde_json::json!({
        "currency": "USD",
        "base_fee": "0",
        "object_storage": {
            "included_gib_month": "0",
            "overage_per_gib_month": format!("{}.{:02}", cents / 100, cents % 100),
        },
    });
    let mut usages = Vec::new();
    for owner in [tenant, idle] {
        price_from(&server, owner, spec.clone(), 2).await;
        server
            .backdate_storage_coverage_for_test(owner, from)
            .await
            .expect("the month is covered from its start");
        let client = endpoint_client(&server, &tenant_key(&server, owner).await);
        usages.push(Usage::connect_with(&client).await.expect("usage connects"));
    }
    let minute = async |day: i64| {
        let path = file_path(tenant);
        let at = from + chrono::TimeDelta::days(day);
        effect(&server, &path, ObjectState::Completed, 60 * GIB, at).await;
        let end = at + chrono::TimeDelta::minutes(1);
        effect(&server, &path, ObjectState::Deleted, 0, end).await;
        at
    };
    // `(charge, total, byte-microseconds)` of last month.
    let month = async |usage: &Usage| {
        let report = over(usage, from, to).await;
        let time = storage_time(&report);
        let estimate = report.estimate.expect("a priced month is estimated");
        let text = |amount: Option<wyrd_spec::accounting::Decimal>| {
            amount.map(|amount| amount.as_str().to_owned())
        };
        (
            text(estimate.storage_amount),
            text(estimate.total_amount),
            time,
        )
    };
    let charged = |amount: &str, minutes: u128| {
        (
            Some(amount.to_owned()),
            Some(amount.to_owned()),
            Some(minutes * u128::from(GIB) * HOUR_MICROS),
        )
    };
    let metered = async || {
        for _ in 0..12 {
            meter(&server).await;
            let report = over(&usages[0], from, to).await;
            if report.storage_period.measured_through == to {
                return;
            }
            assert_eq!(
                report.estimate.expect("an estimate").storage_amount,
                None,
                "a month with hours still to measure has no charge"
            );
            server
                .age_storage_pass_for_test()
                .await
                .expect("an hour passes between two passes");
        }
        panic!("last month is not measured");
    };

    minute(10).await;
    assert_eq!(month(&usages[0]).await, (None, None, None));
    metered().await;
    assert_eq!(month(&usages[0]).await, charged("0.01", 1));
    assert_eq!(
        month(&usages[1]).await,
        charged("0", 0),
        "an idle workspace is a measured zero"
    );

    let late = minute(5).await;
    metered().await;
    assert_eq!(
        month(&usages[0]).await,
        charged("0.02", 2),
        "the late lifetime adds its own minute and keeps the first"
    );

    let contested = file_path(tenant);
    let at = late + chrono::TimeDelta::minutes(30);
    for size in [1, 2] {
        effect(&server, &contested, ObjectState::Completed, size, at).await;
    }
    meter(&server).await;
    assert_eq!(
        month(&usages[0]).await,
        (None, None, None),
        "effects without a provable order withhold the month"
    );
    assert_eq!(month(&usages[1]).await, charged("0", 0));

    server.shutdown().await.expect("the pod stops");
}

/// Storage history from a year ago is still kept and read exactly.
///
/// # Panics
/// Panics when the old day is not retained, not measured, or differs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_year_old_storage_day_is_retained_and_read_exactly() {
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    let from = month_start_of(
        Utc::now()
            .checked_sub_months(chrono::Months::new(12))
            .expect("a year ago"),
    );
    server
        .backdate_storage_coverage_for_test(tenant, from)
        .await
        .expect("coverage starts a year ago");
    let path = file_path(tenant);
    let at = from + chrono::TimeDelta::hours(5);
    let end = at + chrono::TimeDelta::minutes(1);
    effect(&server, &path, ObjectState::Completed, 60 * GIB, at).await;
    effect(&server, &path, ObjectState::Deleted, 0, end).await;
    meter(&server).await;

    let report = over(&usage, from, from + chrono::TimeDelta::days(1)).await;
    assert!(report.retained_from <= from, "a year is within retention");
    assert_eq!(
        storage_time(&report),
        Some(u128::from(GIB) * HOUR_MICROS),
        "one GiB-hour a year ago"
    );
    server.shutdown().await.expect("the pod stops");
}

/// One origin's `(name, closing bytes, object count, byte time)` in an hour.
type Measure = (&'static str, i64, i64, i128);

/// Publishes `measures` as proven rows of `tenant`'s hour `start` under
/// `revision`, as a reducer's delivery would land.
///
/// # Panics
/// Panics when Scribe does not accept the rows.
async fn publish_storage_revision(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    start: chrono::DateTime<Utc>,
    measures: &[Measure],
    revision: i64,
) {
    let count = measures.len();
    let int64 = |value: fn(&Measure) -> i64| -> arrow::array::ArrayRef {
        Arc::new(Int64Array::from_iter_values(measures.iter().map(value)))
    };
    let columns: Vec<arrow::array::ArrayRef> = vec![
        Arc::new(
            arrow::array::TimestampMicrosecondArray::from(vec![start.timestamp_micros(); count])
                .with_timezone(wyrd_spec::vala::api::UTC_TIME_ZONE),
        ),
        Arc::new(StringArray::from_iter_values(
            measures.iter().map(|measure| measure.0),
        )),
        int64(|measure| measure.1),
        Arc::new(
            arrow::array::Decimal128Array::from_iter_values(
                measures.iter().map(|measure| measure.3),
            )
            .with_precision_and_scale(38, 0)
            .expect("the measure fits"),
        ),
        int64(|measure| measure.2),
        Arc::new(arrow::array::BooleanArray::from(vec![true; count])),
        Arc::new(Int64Array::from(vec![revision; count])),
    ];
    let rows = RecordBatch::try_new(
        Arc::new(Schema::new(
            <StorageHourlyTable as DomainTable>::arrow_fields(),
        )),
        columns,
    )
    .expect("a storage revision builds");
    let (sender, acked) = tokio::sync::oneshot::channel();
    server
        .state()
        .bifrost
        .scribe_outbox()
        .reserve_until(1, std::time::Instant::now() + Duration::from_secs(10))
        .await
        .expect("the outbox admits the revision")
        .stage(
            tenant,
            wyrd_server_outbox::ScribeWrite::StorageHourly {
                delivery: Uuid::now_v7(),
                rows,
                acked: std::sync::Mutex::new(Some(sender)),
            },
        );
    acked.await.expect("Scribe accepts the revision");
}

/// Late deletions replace the origins they empty from their own hour on, an
/// hour still running is never charged, and a revision that is not whole is
/// never read as a measure.
///
/// # Panics
/// Panics when a replaced origin keeps its charge, an open hour is charged,
/// or a missing, substituted or conflicting origin is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_effects_replace_whole_hours_and_partial_revisions_are_unproven() {
    let server = WyrdTestServer::start_bound().await.expect("pod starts");
    let tenant = server.data_tenant_id();
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    let hour = chrono::TimeDelta::hours;
    let to = floor_hour(Utc::now());
    let from = to - hour(3);
    let rum = tenant_path::rum_source(tenant, Uuid::now_v7(), Uuid::now_v7());
    let file = file_path(tenant);
    effect(&server, &rum, ObjectState::Completed, 10, from - hour(9)).await;
    effect(&server, &file, ObjectState::Completed, 20, from - hour(9)).await;
    server
        .backdate_storage_coverage_for_test(tenant, from)
        .await
        .expect("three hours are covered");
    meter(&server).await;
    assert_eq!(
        storage_time(&over(&usage, from, to).await),
        Some(90 * HOUR_MICROS),
        "objects stored before the range count from its start"
    );

    effect(&server, &rum, ObjectState::Deleted, 0, from + hour(1)).await;
    meter(&server).await;
    assert_eq!(
        storage_time(&over(&usage, from, to).await),
        Some((30 + 20 + 20) * HOUR_MICROS),
        "a disappeared origin is replaced from the hour it emptied"
    );
    effect(&server, &file, ObjectState::Deleted, 0, from + hour(1)).await;
    meter(&server).await;
    assert_eq!(
        storage_time(&over(&usage, from, to).await),
        Some(30 * HOUR_MICROS),
        "an emptied workspace keeps only the hour it occupied"
    );

    let open = floor_hour(Utc::now());
    let running = over(&usage, from, open + hour(1)).await;
    assert!(
        running.storage_period.provisional && running.storage_period.measured_through <= open,
        "the running hour is not measured yet: {:?}",
        running.storage_period
    );

    let origins = wyrd_spec::storage::ObjectOrigin::ALL;
    let all = origins.map(|origin| (origin.as_str(), 0, 0, 7_i128));
    let standalone = origins.iter().filter(|origin| !origin.is_bifrost()).count();
    let beside = |other: Measure| {
        let mut rows = all.to_vec();
        rows.push(other);
        rows
    };
    let file = "file_upload";
    let mut substituted = all.to_vec();
    substituted[0].0 = "unknown_origin";
    for (rows, number, proven) in [
        (all[1..].to_vec(), 1_001, false),
        (beside((file, 0, 0, 8)), 1_002, false),
        (all.to_vec(), 1_003, true),
        (beside((file, 1, 0, 7)), 1_004, false),
        (beside((file, 0, 1, 7)), 1_005, false),
        (substituted, 1_006, false),
        (beside((file, 0, 0, 7)), 1_007, true),
    ] {
        publish_storage_revision(&server, tenant, from, &rows, number).await;
        assert_eq!(
            storage_time(&over(&usage, from, from + hour(1)).await),
            proven.then(|| 7 * u128::try_from(standalone).expect("a count")),
            "revision {number} counts only when it holds each origin once and agrees with itself"
        );
    }

    server.shutdown().await.expect("pod stops");
}

/// Effects either side of an hour whose order is unproven withdraw the hour
/// already charged before the second one was read.
///
/// Both effects were issued before either was confirmed. The deletion just
/// after the hour is recorded before the completion just before it, so the first pass publishes the hour from the completion alone and the
/// next one finds the conflict.
///
/// # Panics
/// Panics when the first pass proves nothing or the conflict leaves the hour
/// charged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unproven_order_across_two_passes_withdraws_the_earlier_hour() {
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    let from = floor_hour(Utc::now());
    let to = from + chrono::TimeDelta::hours(1);
    let second = chrono::TimeDelta::seconds(1);
    let path = file_path(tenant);
    effect(&server, &path, ObjectState::Deleted, 0, to + second).await;
    effect(&server, &path, ObjectState::Completed, 5, to - second).await;
    server
        .backdate_storage_coverage_for_test(tenant, from)
        .await
        .expect("the hour is covered from its start");
    server
        .close_storage_hour_for_test(to)
        .await
        .expect("the hour closes");
    meter(&server).await;
    let charged = over(&usage, from, to).await;
    assert_eq!(charged.storage_period.measured_through, to);
    assert_eq!(
        charged.storage_period.standalone_byte_microseconds.as_str(),
        "5000000",
        "five bytes for the hour's last second"
    );

    server
        .close_storage_hour_for_test(to + chrono::TimeDelta::hours(1))
        .await
        .expect("the next hour closes");
    meter(&server).await;
    let withdrawn = over(&usage, from, to).await;
    assert_eq!(
        (
            withdrawn.storage_period.measured_through,
            withdrawn.storage_period.provisional
        ),
        (from, true),
        "an hour whose last effect may have come second is not proven"
    );
    server.shutdown().await.expect("the pod stops");
}

/// A write the backend applied before another replica's deletion, but answered
/// only after it, is confirmed and recorded last although the object is gone.
/// Neither order of confirmation nor of arrival is taken for the backend's, so
/// the hour is withheld rather than charged for an object nobody stores.
///
/// # Panics
/// Panics when a replica's mutation fails or the hour is charged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_answered_after_another_replicas_deletion_is_never_charged() {
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    let from = floor_hour(Utc::now());
    let to = from + chrono::TimeDelta::hours(1);
    let backend: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let replica = || {
        let recorder = ObjectRecorder::default();
        recorder.bind(Arc::new(Arc::clone(server.state().bifrost.scribe_outbox())));
        RecordedObjectStore::new(
            Arc::clone(&backend),
            recorder,
            ObjectScope::Standalone,
            server.state().storage.backend(),
        )
    };
    let (writer, deleter) = (replica(), replica());
    let path = file_path(tenant).location();

    let answering = writer
        .reserve(&path, ObjectState::Completed)
        .expect("the inventory has room")
        .expect("a File is recorded");
    backend
        .put(&path, "bytes".into())
        .await
        .expect("the backend applies the write");
    deleter.delete(&path).await.expect("the deletion succeeds");
    answering.confirm(ObjectState::Completed, 5, ObjectDetail::default());
    backend.head(&path).await.expect_err("the object is gone");
    for replica in [&writer, &deleter] {
        while !replica.recorder().coverage().idle {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    server
        .backdate_storage_coverage_for_test(tenant, from)
        .await
        .expect("the hour is covered from its start");
    server
        .close_storage_hour_for_test(to)
        .await
        .expect("the hour closes");
    meter(&server).await;
    let period = over(&usage, from, to).await.storage_period;
    assert_eq!(
        (
            period.measured_through,
            period.standalone_byte_microseconds.as_str()
        ),
        (from, "0"),
        "no hour is measured from an object that is gone"
    );
    server.shutdown().await.expect("the pod stops");
}

/// A gap a producer widens while a pass withdraws the hours past it is not
/// cleared by that pass's new baseline: the hours it newly reaches are still
/// published as proven, so the next pass withdraws them first.
///
/// A trigger widens the gap in the statement that commits the withdrawal,
/// which is where another server's report can land unseen.
///
/// # Panics
/// Panics when the wider gap is cleared, or one of its hours is still charged
/// once a baseline replaced it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gap_widened_during_a_withdrawal_withdraws_its_own_hours_first() {
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    let hour = chrono::TimeDelta::hours;
    let to = floor_hour(Utc::now());
    let from = to - hour(4);
    let (wider, gap) = (from + hour(1), from + hour(3));
    let written = from - hour(9);
    effect(
        &server,
        &file_path(tenant),
        ObjectState::Completed,
        10,
        written,
    )
    .await;
    server
        .backdate_storage_coverage_for_test(tenant, from)
        .await
        .expect("four hours are covered");
    meter(&server).await;
    let whole = over(&usage, from, to).await;
    assert_eq!(storage_time(&whole), Some(40 * HOUR_MICROS));

    let operator = server.operator_pool();
    let coverage = async || {
        coverage::storage_coverage(&operator, tenant.as_uuid())
            .await
            .expect("coverage reads")
    };
    coverage::advance_storage_producer(
        &operator,
        Uuid::now_v7(),
        to,
        Utc::now(),
        Duration::ZERO,
        &[(tenant.as_uuid(), gap)],
    )
    .await
    .expect("the gap is reported");
    let superuser = server
        .pg_fixture()
        .superuser_pool()
        .expect("superuser pool");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION public.widen_gap() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             NEW.uncertain_from := '{}'; NEW.uncertain_at := clock_timestamp(); RETURN NEW; \
         END $$; \
         CREATE TRIGGER widen_gap BEFORE UPDATE ON wyrd.storage_coverage FOR EACH ROW \
         WHEN (NEW.data_tenant_id = '{tenant}' AND NEW.revision = OLD.revision \
               AND NEW.facts_seen_through > OLD.facts_seen_through) \
         EXECUTE FUNCTION public.widen_gap()",
        wider.to_rfc3339()
    )))
    .execute(&superuser)
    .await
    .expect("the trigger installs");
    meter(&server).await;
    let widened = coverage().await;
    assert_eq!(
        (widened.covered_from, widened.uncertain_from),
        (Some(from), Some(wider)),
        "the wider gap outlives the pass that never saw it"
    );
    let withheld = over(&usage, from, to).await.storage_period;
    assert_eq!(
        (withheld.measured_through, withheld.complete),
        (wider, false)
    );

    sqlx::raw_sql("DROP FUNCTION public.widen_gap() CASCADE")
        .execute(&superuser)
        .await
        .expect("the trigger drops");
    meter(&server).await;
    let replaced = coverage().await;
    assert_eq!(replaced.uncertain_from, None, "a new baseline begins");
    assert!(replaced.covered_from > Some(to));
    for start in [wider, wider + hour(1), gap] {
        let read = over(&usage, start, start + hour(1)).await;
        assert_eq!(storage_time(&read), None, "{start} was withdrawn");
    }
    server.shutdown().await.expect("the pod stops");
}

/// A report's proven storage follows corrections as they are published, not
/// the last capacity measurement.
///
/// A correction shows while the capacity listing fails. One claimed and never
/// finished withholds the hours it covers, its rows change nothing when they
/// land after a newer revision, and it can no longer be committed. Two passes
/// racing on one correction settle on its measure without ever showing the
/// withdrawn one.
///
/// # Panics
/// Panics when a report charges a withdrawn hour, a stale publication counts,
/// or the passes do not settle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reported_storage_follows_corrections_whatever_else_fails() {
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    let hour = chrono::TimeDelta::hours;
    let to = floor_hour(Utc::now());
    let from = to - hour(4);
    let (first, second) = (file_path(tenant), file_path(tenant));
    for path in [&first, &second] {
        effect(&server, path, ObjectState::Completed, 10, from - hour(9)).await;
    }
    server
        .backdate_storage_coverage_for_test(tenant, from)
        .await
        .expect("four hours are covered");
    meter(&server).await;
    let time = async || storage_time(&over(&usage, from, to).await);
    assert_eq!(time().await, Some(80 * HOUR_MICROS));

    // A link back to its own directory cannot be walked, which fails the
    // capacity refresh.
    let wyrd_storage::settings::BackendConfig::Local { root } =
        server.state().storage.backend_config()
    else {
        panic!("test server must use local storage backend");
    };
    let unlistable = root.join(format!("{tenant}/evidence/loop"));
    let parent = unlistable.parent().expect("parent dir");
    std::fs::create_dir_all(parent).expect("creates parent dir");
    std::os::unix::fs::symlink(parent, &unlistable).expect("links the directory to itself");
    server
        .state()
        .storage
        .list_tenant_standalone_usage(tenant)
        .await
        .expect_err("the capacity listing fails");
    effect(&server, &first, ObjectState::Deleted, 0, from + hour(3)).await;
    server.meter_storage().await.expect("the pass runs");
    assert_eq!(
        time().await,
        Some(70 * HOUR_MICROS),
        "the correction shows although capacity could not be measured"
    );
    std::fs::remove_file(&unlistable).expect("removes the link");

    // Another reducer claims hours from the second on, and stops there.
    let operator = server.operator_pool();
    let seen = coverage::storage_coverage(&operator, tenant.as_uuid())
        .await
        .expect("coverage reads");
    let stale = coverage::claim_storage_revision(
        &operator,
        tenant.as_uuid(),
        seen.revision,
        from + hour(1),
    )
    .await
    .expect("the claim runs")
    .expect("the claim wins");
    let withheld = over(&usage, from, to).await;
    assert_eq!(
        (
            withheld.storage_period.measured_through,
            storage_time(&withheld)
        ),
        (from + hour(1), None),
        "an unfinished correction withholds its hours"
    );
    meter(&server).await;
    assert_eq!(time().await, Some(70 * HOUR_MICROS));
    let all = wyrd_spec::storage::ObjectOrigin::ALL.map(|origin| (origin.as_str(), 9, 9, 9_i128));
    publish_storage_revision(&server, tenant, from + hour(1), &all, stale).await;
    assert_eq!(
        time().await,
        Some(70 * HOUR_MICROS),
        "the older revision's late rows change nothing"
    );
    assert!(
        !coverage::commit_storage_hours(&operator, tenant.as_uuid(), stale, to, to, None)
            .await
            .expect("the commit runs"),
        "a superseded reducer cannot commit"
    );

    effect(&server, &second, ObjectState::Deleted, 0, from + hour(2)).await;
    let race = async {
        let (one, two) = tokio::join!(server.meter_storage(), server.meter_storage());
        one.expect("one pass runs");
        two.expect("the other pass runs");
    };
    let watch = async {
        for _ in 0..10 {
            let read = time().await;
            assert!(
                [None, Some(70 * HOUR_MICROS), Some(50 * HOUR_MICROS)].contains(&read),
                "no mixture of two revisions is charged: {read:?}"
            );
        }
    };
    tokio::join!(race, watch);
    meter(&server).await;
    assert_eq!(time().await, Some(50 * HOUR_MICROS));
    server.shutdown().await.expect("the pod stops");
}

/// A graceful restart leaves no gap in storage history, a pass whose
/// acknowledgement was lost replays to the same measure, and a server that
/// stopped without closing ends every workspace's proven history where it
/// last proved it, while current capacity stays measured.
///
/// # Panics
/// Panics when a restart or replay changes the measure, or an hour after the
/// lost server's last proof is charged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn storage_history_survives_restart_and_stops_at_a_lost_server() {
    let data_root = tempfile::tempdir().expect("durable Bifrost data root");
    let builder =
        || WyrdTestServer::builder().with_durable_bifrost_data_root(data_root.path().to_path_buf());
    let server = builder().start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let key = tenant_key(&server, tenant).await;
    let hour = chrono::TimeDelta::hours;
    let to = floor_hour(Utc::now());
    let from = to - hour(6);
    effect(
        &server,
        &file_path(tenant),
        ObjectState::Completed,
        50,
        from + chrono::TimeDelta::minutes(30),
    )
    .await;
    server
        .backdate_storage_coverage_for_test(tenant, from)
        .await
        .expect("six hours are covered");

    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("the pod restarts on its retained data root");
    let usage = Usage::connect_with(&endpoint_client(&server, &key))
        .await
        .expect("usage connects");
    let expected = Some(50 * (5 * HOUR_MICROS + HOUR_MICROS / 2));
    meter(&server).await;
    assert_eq!(
        storage_time(&over(&usage, from, to).await),
        expected,
        "a graceful restart is not a gap"
    );

    // The hours are published but their commit never reached PostgreSQL.
    server
        .backdate_storage_coverage_for_test(tenant, from)
        .await
        .expect("the commit is lost");
    meter(&server).await;
    assert_eq!(
        storage_time(&over(&usage, from, to).await),
        expected,
        "replaying a published pass changes nothing"
    );

    // Another workspace, whose hours are still due when the loss is found.
    let other = server
        .seed_tenant(&unique_table("storage_lost"))
        .await
        .expect("another workspace is seeded");
    let key = tenant_key(&server, other).await;
    let theirs = Usage::connect_with(&endpoint_client(&server, &key))
        .await
        .expect("usage connects");
    effect(
        &server,
        &file_path(other),
        ObjectState::Completed,
        10,
        from - hour(1),
    )
    .await;
    server
        .backdate_storage_coverage_for_test(other, from)
        .await
        .expect("six hours are covered");
    server
        .lose_storage_producer_for_test(from + hour(2) + chrono::TimeDelta::minutes(10))
        .await
        .expect("another server is lost");
    meter(&server).await;
    assert_eq!(
        storage_time(&over(&theirs, from, from + hour(2)).await),
        Some(20 * HOUR_MICROS),
        "the hours the lost server proved are kept"
    );
    let gap = over(&theirs, from, to).await;
    assert_eq!(
        (storage_time(&gap), gap.storage_period.provisional),
        (None, true),
        "the hours after its last proof are unknown and never final, not zero"
    );
    assert!(gap.storage.is_some(), "current capacity stays measured");
    server.shutdown().await.expect("the pod stops");
}

/// Geometry with a 1 MiB hot target so batches >= 256 KiB publish directly
/// while smaller batches take the staged-member path.
fn direct_threshold_geometry() -> bifrost_oracle::scribe::geometry::ScribeGeometry {
    use bifrost_oracle::scribe::geometry::{DEFAULT_GENERATION_MAX_AGE, ScribeGeometry};
    ScribeGeometry::for_memtable_budget(
        256 * 1024 * 1024,
        4 * 1024 * 1024,
        DEFAULT_GENERATION_MAX_AGE,
        1024 * 1024,
    )
    .expect("valid direct-threshold geometry")
}

/// Builds a two-column `(value, label)` batch of `count` rows whose retained
/// Arrow size exceeds the 256 KiB direct-claim threshold (`1 MiB / 4`).
fn direct_usage_batch(count: usize) -> (RecordBatch, u64) {
    let values: Vec<i64> = (0..i64::try_from(count).expect("count fits i64")).collect();
    let label = "direct-claim-usage-payload-0123456789";
    let labels: Vec<&str> = vec![label; count];
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("value", DataType::Int64, false),
            Field::new("label", DataType::Utf8, false),
        ])),
        vec![
            Arc::new(Int64Array::from(values)),
            Arc::new(StringArray::from(labels)),
        ],
    )
    .expect("direct usage batch");
    let logical_bytes =
        u64::try_from(count).expect("count") * (8 + u64::try_from(label.len()).expect("label len"));
    (batch, logical_bytes)
}

/// Counts committed `vala.file_list` objects for `tenant` and Datasets table `name`.
async fn count_file_list_rows(server: &WyrdTestServer, tenant: DataTenantId, name: &str) -> usize {
    server
        .published_hot_files_for_test(tenant, BifrostNamespace::Datasets.as_str(), name)
        .await
        .expect("published hot files are inspectable")
        .len()
}

/// `tenant`'s recorded custom-data deltas as `(accepted_at, bytes)`, each
/// delivered delta once, oldest first.
///
/// # Panics
/// Panics when the recorded usage cannot be read.
async fn accepted_deltas(
    server: &WyrdTestServer,
    tenant: DataTenantId,
) -> Vec<(chrono::DateTime<Utc>, u64)> {
    use arrow::datatypes::{Int64Type, TimestampMicrosecondType};

    let client = endpoint_client(server, &tenant_key(server, tenant).await);
    let mut stream = wyrd_client::Bifrost::query_only(&client)
        .query(&BifrostQueryRequest {
            sql: format!(
                "SELECT DISTINCT delivery_id, accepted_at, bytes_delta FROM {USAGE_HOURLY_TABLE} \
                 WHERE source = 'custom_data' ORDER BY accepted_at"
            ),
            params: Vec::new(),
            deadline_ms: Some(60_000),
            profile: false,
            row_limit: None,
        })
        .await
        .expect("the recorded usage query starts");
    let mut deltas = Vec::new();
    while let Some(batch) = stream.next_batch().await.expect("the recorded usage reads") {
        let at = batch.column(1).as_primitive::<TimestampMicrosecondType>();
        let bytes = batch.column(2).as_primitive::<Int64Type>();
        for row in 0..batch.num_rows() {
            deltas.push((
                chrono::DateTime::from_timestamp_micros(at.value(row)).expect("in range"),
                u64::try_from(bytes.value(row)).expect("a positive delta"),
            ));
        }
    }
    deltas
}

/// Counts fenced `bifrost.system.usage_hourly` deliveries for `tenant`.
async fn count_usage_fences(pool: &wyrd_sql::OperatorPool, tenant: DataTenantId) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM vala.scribe_batch_commits \
         WHERE data_tenant_id = $1 AND logical_table_fqn = 'bifrost.system.usage_hourly'",
    )
    .bind(tenant.as_uuid())
    .fetch_one(pool.pool())
    .await
    .expect("count usage delivery fences")
}

/// A direct-claim generation whose usage delivery fails after `vala.file_list`
/// commits preserves its durable pending usage custody across real pod restarts,
/// delivers real `bifrost.system.usage_hourly` rows through `ScribeUsageEmitter`
/// once on restart, and remains exact once across a second restart.
///
/// # Panics
///
/// Panics when direct publication, outage deferral, restart recovery, or real
/// durable `Usage` readback disagrees with the exact once-only row/byte totals.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_claim_recovers_real_durable_usage_once_across_restart() {
    let data_root = tempfile::tempdir().expect("durable Bifrost data root");
    let builder = || {
        WyrdTestServer::builder()
            .with_durable_bifrost_data_root(data_root.path().to_path_buf())
            .with_scribe_geometry_for_test(direct_threshold_geometry())
    };
    let server = builder().start_bound().await.expect("pod starts");
    let tenant = server.data_tenant_id();
    let name = unique_table("direct_usage_recovery");
    let table = register_named(&server, tenant, &name).await;
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    let usage = Usage::connect_with(&client).await.expect("usage connects");

    // Block `ScribeUsageEmitter` before ACK so the direct claim commits
    // `vala.file_list` and defers accounting to durable `usage_pending` custody.
    let scribe = server.bifrost_scribe().expect("pod owns Scribe");
    let faulting = Arc::new(TenantFaultingUsageEmitter {
        blocked: tenant,
        blocked_attempts: std::sync::atomic::AtomicUsize::default(),
        delivered_other: Arc::new(std::sync::atomic::AtomicUsize::default()),
        inner: Arc::new(ScribeUsageEmitter::new(
            server.state().bifrost.scribe_outbox().clone(),
        )),
    });
    scribe.set_usage_emitter(faulting.clone());

    let row_count = 8_000_usize;
    let (batch, expected_bytes) = direct_usage_batch(row_count);
    let expected_rows = u64::try_from(row_count).expect("row count");
    append_batch(&client, &table, Uuid::now_v7(), &batch)
        .await
        .expect("direct batch accepted");
    scribe
        .flush_writable_for_test()
        .await
        .expect("direct generation freezes");
    await_persistence_drained(&scribe).await;
    assert_eq!(published_rows(&server, tenant, &name).await, expected_rows);
    assert_eq!(count_file_list_rows(&server, tenant, &name).await, 1);
    assert!(
        faulting
            .blocked_attempts
            .load(std::sync::atomic::Ordering::Acquire)
            >= 1
    );
    assert!(scribe.oldest_unemitted_usage_at().is_some());
    assert_eq!(custom(&read(&usage).await), (0, 0));
    drop(faulting);
    drop(scribe);

    // Restart #1 with normal production `ScribeUsageEmitter` restored.
    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("pod restarts #1");
    let usage = Usage::connect_with(&endpoint_client(&server, &key))
        .await
        .expect("usage reconnects #1");
    server.flush_bifrost().await.expect("flush pending usage");
    server.flush_bifrost().await.expect("flush usage_hourly");
    assert_eq!(
        server
            .bifrost_scribe()
            .expect("scribe")
            .oldest_unemitted_usage_at(),
        None
    );
    assert_eq!(custom(&read(&usage).await), (expected_bytes, expected_rows));
    assert_eq!(published_rows(&server, tenant, &name).await, expected_rows);
    assert_eq!(count_file_list_rows(&server, tenant, &name).await, 1);
    // Settle the audit row emitted by `read(&usage)` before snapshotting fences.
    server.settle_bifrost_outbox().await.expect("audit settles");
    server.flush_bifrost().await.expect("audit flushes");
    let fences_after_restart1 = count_usage_fences(&server.operator_pool(), tenant).await;
    assert!(fences_after_restart1 >= 1);

    // Restart #2: flush BEFORE issuing any new HTTP request so zero audit rows
    // are emitted, proving restart #2 produces zero duplicate usage_hourly fences.
    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("pod restarts #2");
    server.flush_bifrost().await.expect("clean flush #2");
    assert_eq!(
        count_usage_fences(&server.operator_pool(), tenant).await,
        fences_after_restart1
    );
    let usage = Usage::connect_with(&endpoint_client(&server, &key))
        .await
        .expect("usage reconnects #2");
    assert_eq!(custom(&read(&usage).await), (expected_bytes, expected_rows));
    assert_eq!(published_rows(&server, tenant, &name).await, expected_rows);
    assert_eq!(count_file_list_rows(&server, tenant, &name).await, 1);
    server.shutdown().await.expect("shutdown");
}

/// Builds a Variant `(value, v)` batch with `count` rows whose append-time
/// O(columns) estimate strictly differs from canonical [`meter_rows`].
fn variant_retry_batch(start: i64, count: usize, route: &str) -> RecordBatch {
    let docs: Vec<String> = (0..count)
        .map(|i| format!(r#"{{"status":{i},"route":"{route}"}}"#))
        .collect();
    let rows: Vec<(i64, &str)> = docs
        .iter()
        .enumerate()
        .map(|(i, s)| (start + i64::try_from(i).expect("i"), s.as_str()))
        .collect();
    super::recovery::variant_batch(&rows)
}

/// Reads the synced daily and monthly UTC ingress budget counters for `tenant`.
async fn synced_ingress_budget_bytes(server: &WyrdTestServer, tenant: DataTenantId) -> (u64, u64) {
    let now = Utc::now();
    let day_start = AccountingPeriod::CalendarDayUtc
        .bounds(now)
        .expect("day bounds")
        .0;
    let month_start = AccountingPeriod::CalendarMonthUtc
        .bounds(now)
        .expect("month bounds")
        .0;
    server
        .state()
        .tenant_policies
        .ingress_budget()
        .sync_once(&server.operator_pool(), None, None)
        .await
        .expect("ingress budget sync succeeds");
    let totals = tenant_policies::read_tenant_ingress_budget_totals(
        &server.operator_pool(),
        tenant,
        day_start,
        month_start,
    )
    .await
    .expect("ingress budget totals read");
    (totals.day_bytes, totals.month_bytes)
}

/// Appends `batch`, arms `arm_fault` so Attempt 1 fails AFTER live ingress
/// reconciliation, confirms the injected fault fired in `faults`, retries via
/// production `ShardOwner` recovery, and asserts exact UTC day/month counter
/// convergence against canonical `bifrost.system.usage_hourly` totals.
async fn assert_variant_retry_phase(
    server: &WyrdTestServer,
    client: &wyrd_client::WyrdClient,
    usage: &Usage,
    name: &str,
    batch: &RecordBatch,
    (prev_custom_bytes, expected_total_rows): (u64, u64),
    (faults, expected_err_substr, arm_fault): (&PersistenceFaults, &str, fn(&PersistenceFaults)),
) -> u64 {
    let tenant = server.data_tenant_id();
    let table_ref = TableRef::new(BifrostNamespace::Datasets, name);
    let table = format!("{}.{name}", BifrostNamespace::Datasets.as_str());
    let est = bifrost_oracle::usage::estimate_ingress_bytes(
        tenant,
        &table_ref,
        std::slice::from_ref(batch),
    );
    append_batch(client, &table, Uuid::now_v7(), batch)
        .await
        .expect("Variant batch accepted");
    arm_fault(faults);
    let scribe = server.bifrost_scribe().expect("pod owns Scribe");
    scribe
        .flush_writable_for_test()
        .await
        .expect("generation freezes");
    await_persistence_drained(&scribe).await;
    let observed_err = faults
        .last_error_for_test()
        .expect("injected post-reconciliation persistence fault must fire on Attempt 1");
    assert!(
        observed_err.contains(expected_err_substr),
        "expected injected fault containing `{expected_err_substr}`, saw `{observed_err}`"
    );
    server
        .settle_bifrost_outbox()
        .await
        .expect("audit outbox settles");
    server.flush_bifrost().await.expect("retry succeeds");
    server.flush_bifrost().await.expect("usage_hourly flushes");
    // Sample IngressBudgetTracker BEFORE `read(usage)` so the usage-read HTTP
    // audit event does not add an extra row after flush.
    let (day_bytes, month_bytes) = synced_ingress_budget_bytes(server, tenant).await;
    let report = read(usage).await;
    let (custom_bytes, custom_rows) = custom(&report);
    let total_canonical: u64 = report.totals.iter().map(|t| t.bytes).sum();
    assert_eq!(custom_rows, expected_total_rows);
    assert_ne!(
        est,
        custom_bytes - prev_custom_bytes,
        "Variant batch must exercise a nonzero estimate-to-canonical delta"
    );
    assert_eq!(day_bytes, total_canonical);
    assert_eq!(month_bytes, total_canonical);
    custom_bytes
}

/// Induces a real persistence failure AFTER live ingress reconciliation on both
/// the staged path (`fail_next_stage_register`) and the direct path
/// (`fail_next_object_write`), lets `ShardOwner` retain and retry each frozen
/// generation through production recovery, and verifies both UTC day and UTC
/// month `IngressBudgetTracker` counters equal the exact canonical bytes
/// recorded in `bifrost.system.usage_hourly` (never `E + 2(C - E)`).
///
/// # Panics
///
/// Panics if either path fails to inject the fault, fails to recover on retry,
/// or produces daily/monthly UTC ingress counters disagreeing with canonical
/// metered bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ingress_reconciliation_retries_staged_and_direct_generations_once() {
    let faults = PersistenceFaults::default();
    let server = WyrdTestServer::builder()
        .with_scribe_geometry_for_test(direct_threshold_geometry())
        .with_scribe_persistence_faults_for_test(faults.clone())
        .start_bound()
        .await
        .expect("pod starts");
    let tenant = server.data_tenant_id();
    let name = unique_table("variant_retry_reconcile");
    faults.target_table_for_test(&name);
    server
        .create_bifrost_table_for_test(CreateTableRequest {
            table: TableRef::new(BifrostNamespace::Datasets, &name),
            user_fields: vec![
                Field::new("value", DataType::Int64, false),
                wyrd_types::variant::variant_field("v", true),
            ],
            tenant,
            attribution: wyrd_spec::auth::Attribution::unresolved(),
            physical_layout: None,
        })
        .await
        .expect("register Variant table");
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    let usage = Usage::connect_with(&client).await.expect("usage connects");

    // 1. Staged path: small Variant batch (< 256 KiB), fault after encode_member.
    let small_batch = variant_retry_batch(0, 32, "api/v1/staged");
    let staged_custom = assert_variant_retry_phase(
        &server,
        &client,
        &usage,
        &name,
        &small_batch,
        (0, 32),
        (
            &faults,
            "stage registration failure",
            PersistenceFaults::fail_next_stage_register,
        ),
    )
    .await;

    // 2. Direct path: large Variant batch (> 256 KiB), fault after PrepareDirectClaim.
    let large_batch = variant_retry_batch(1_000, 6_000, "api/v1/direct-claim-payload-0123456789");
    let _ = assert_variant_retry_phase(
        &server,
        &client,
        &usage,
        &name,
        &large_batch,
        (staged_custom, 6_032),
        (
            &faults,
            "direct object-store write failure",
            PersistenceFaults::fail_next_object_write,
        ),
    )
    .await;
    server.shutdown().await.expect("shutdown");
}
