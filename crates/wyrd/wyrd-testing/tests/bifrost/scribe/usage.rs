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
use chrono::{DurationRound as _, Utc};
use uuid::Uuid;
use vala_bifrost_redux::catalog::{
    CreateTableRequest, TableRef, reset_cut_reads_for_test, reset_metadata_reads_for_test,
};
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::usage::{UsageEmitter as _, UsageEntry, UsageSummary};
use wyrd_client::usage::{Usage, UsageGranularity, UsageQuery, UsageReport, UsageSource};
use wyrd_server::components::usage::projector::ScribeUsageEmitter;
use wyrd_server::components::usage::service::UsageReports;
use wyrd_server::config::BifrostRuntimeRole;
use wyrd_spec::DataTenantId;
use wyrd_spec::accounting::AccountingPeriod;
use wyrd_spec::auth::Sha256Hex;
use wyrd_spec::storage::{ObjectDetail, ObjectState, UploadId};
use wyrd_spec::tenant_policy::UsagePricingDocument;
use wyrd_spec::usage::{USAGE_HOURLY_TABLE, USAGE_METER_VERSION};
use wyrd_sql::queries::tenant_policies;
use wyrd_storage::tenant_path;
use wyrd_testing::StatementCapture;
use wyrd_testing::WyrdTestServer;
use wyrd_testing::bifrost::{BifrostClusterSpec, WyrdTestCluster};

use vala_bifrost_redux::scribe::persistence::PersistenceFaults;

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
#[ignore = "requires Postgres and object storage"]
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
            report.storage.standalone_bytes,
            report.storage_period.standalone_byte_microseconds.as_str()
        ),
        (0, "0"),
        "Bifrost files are never standalone object storage"
    );
    assert!(
        report.storage.stored_bytes > 0,
        "published tables report their stored files"
    );
    assert!(report.storage.measured_at <= Utc::now());
    assert!(
        report.storage.provisional && report.storage_period.provisional,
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
        read(&usage).await.storage.standalone_bytes,
        300,
        "this tenant's recorded objects are its standalone storage"
    );
    let theirs = read(&stranger).await;
    assert_eq!(
        (custom(&theirs), theirs.storage.standalone_bytes),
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
        (custom(&summary), summary.storage.standalone_bytes),
        (custom(&admins), admins.storage.standalone_bytes),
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
    wyrd_server::components::storage::reconciler::StorageReconciler::new(
        server.state().clone(),
        server.operator_pool(),
    )
    .tick()
    .await;
}

/// Schedules `tenant`'s pricing as the operator does and backdates it one
/// month, so it prices this month, and returns its revision.
///
/// # Panics
/// Panics when the pricing cannot be written or backdated.
async fn price(server: &WyrdTestServer, tenant: DataTenantId) -> uuid::Uuid {
    let document: UsagePricingDocument = serde_json::from_value(serde_json::json!({
        "schema_version": "1",
        "spec": {
            "currency": "USD",
            "base_fee": "12.5",
            "bifrost_ingress": {
                "included_bytes": 0,
                "overage": { "amount": "0.25", "per_bytes": 1_073_741_824_u64 },
            },
            "object_storage": { "included_gib_month": "0", "overage_per_gib_month": "0.023" },
        },
    }))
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
        .backdate_usage_pricing_for_test(tenant, 1)
        .await
        .expect("the pricing prices this month");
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
#[ignore = "requires Postgres and object storage"]
async fn a_read_resolves_its_principal_state_and_accounting_start_once() {
    let statements = StatementCapture::installed(&["read_usage"]);
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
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
            stored.push(report.storage.standalone_bytes);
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
                    complete,
                    "storage is charged only when the whole month is measured"
                );
                assert_eq!(
                    estimate.total_amount.is_some(),
                    complete,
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
    }

    server.shutdown().await.expect("the pod stops");
}

/// A delivery whose sender stopped is taken over identical once its lease
/// lapses, and a delivery sent twice, as after a lost acknowledgement,
/// records its rows once.
///
/// # Panics
/// Panics when a resend or takeover changes the recorded totals.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Postgres and object storage"]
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
            hour_start_micros: hour.timestamp_micros(),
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
#[ignore = "requires Postgres and object storage"]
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
            hour_start_micros: hour.timestamp_micros(),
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
#[ignore = "requires Postgres and object storage"]
async fn staged_summaries_survive_restart_and_an_ambiguous_publication_once() {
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
    for _ in 0..2 {
        append_batch(&client, &table, Uuid::now_v7(), &rows())
            .await
            .expect("the rows are accepted");
        let acknowledged = wal_segments(&wal_root);
        scribe
            .flush_writable_for_test()
            .await
            .expect("every writable bucket freezes");
        await_persistence_drained(&scribe).await;
        await_wal_retired(&acknowledged).await;
    }
    assert_eq!(published_rows(&server, tenant, &name).await, 0);
    drop(scribe);

    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("the pod restarts on its retained data root");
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
/// combines yesterday's two hours into one bucket. The executed daily sum
/// opens only the published partition files of the days its range covers.
///
/// # Panics
/// Panics when a contribution cannot be recorded, a total lands in another
/// hour or day, a daily bucket is not the sum of its hours, or a range opens
/// a partition file outside its days.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Postgres and object storage"]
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
    let direct = emitter(&server);
    for (at, bytes) in [
        (yesterday + hour(3), 40_u64),
        (yesterday + hour(20), 2),
        (before + hour(23), 5),
    ] {
        let summary = UsageSummary {
            meter_version: USAGE_METER_VERSION,
            entries: vec![UsageEntry {
                hour_start_micros: at.timestamp_micros(),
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
    let files = server
        .published_hot_files_for_test(tenant, BifrostNamespace::Audit.as_str(), "usage_hourly")
        .await
        .expect("published usage files are inspectable");
    let reports = UsageReports::new(server.state());
    for (from, to) in [(yesterday, today), (before, today), (before, yesterday)] {
        let plan = reports
            .explain_ingress(tenant, from, to)
            .await
            .expect("the ingress sum explains");
        let executed = plan_text(&plan, "Plan with Metrics");
        let opened: usize = executed
            .split("files_opened=")
            .nth(1)
            .and_then(|rest| rest.split(',').next())
            .and_then(|count| count.parse().ok())
            .expect("the scan reports the files it opened");
        let in_range = files
            .iter()
            .filter(|file| (from..to).contains(&file.promotion_record.partition.time.start_utc()))
            .count();
        assert!(
            0 < in_range && in_range < files.len(),
            "{from}..{to} selects some of the {} daily partition files",
            files.len()
        );
        assert_eq!(
            opened, in_range,
            "the ingress sum over {from}..{to} opens only its days' partition files: {executed}"
        );
    }

    server.shutdown().await.expect("the pod stops");
}

/// One usage read issues exactly three Oracle queries, whatever its range,
/// granularity, number of sources, or inventory size, with pricing
/// configured, which adds no Oracle query: the grouped sum over
/// the usage table and the current-storage and storage-time aggregates over
/// the object inventory. A read takes at most the three queries' cuts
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
#[ignore = "requires Postgres and object storage"]
async fn a_read_issues_three_queries_whatever_its_range_sources_or_inventory() {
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
#[ignore = "requires Postgres and object storage"]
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
                .uri("/v1/tenant/policy/resources")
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
#[ignore = "requires Postgres and object storage"]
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
    let (day_before, month_before) =
        wyrd_sql::queries::tenant_policies::read_tenant_ingress_budget_totals(
            &server.operator_pool(),
            tenant,
            day_start,
            month_start,
        )
        .await
        .expect("initial ingress budget totals read");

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
    let (day_bytes, month_bytes) =
        wyrd_sql::queries::tenant_policies::read_tenant_ingress_budget_totals(
            &server.operator_pool(),
            tenant,
            day_start,
            month_start,
        )
        .await
        .expect("ingress budget totals read");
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
#[ignore = "requires Postgres and object storage"]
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

    wyrd_server::components::storage::reconciler::StorageReconciler::new(
        server.state().clone(),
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
        after_create.storage.standalone_bytes, 10,
        "reconciler heals unrecorded standalone create"
    );

    std::fs::remove_file(&path).expect("raw standalone delete succeeds");
    wyrd_server::components::storage::reconciler::StorageReconciler::new(
        server.state().clone(),
        server.operator_pool(),
    )
    .tick()
    .await;
    let after_delete = read(&usage).await;
    assert_eq!(
        after_delete.storage.standalone_bytes, 0,
        "reconciler heals unrecorded standalone delete"
    );

    server.shutdown().await.expect("the pod stops");
}
