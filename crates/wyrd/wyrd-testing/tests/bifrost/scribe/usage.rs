//! Tenant ingress accounting from accepted rows to the tenant usage read.
//!
//! Each journey appends rows of known logical size through the public ingest
//! door, publishes them through the pod's own Scribe, records the published
//! summaries through the background projector, and reads the tenant's usage
//! through the public Rust client. Restart and an ambiguous publication
//! restore and reconcile staged summaries without counting them twice.

use std::sync::Arc;
use std::time::Duration;

use arrow::array::{Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use chrono::{DurationRound as _, Utc};
use uuid::Uuid;
use vala_bifrost_redux::catalog::{CreateTableRequest, TableRef};
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_sql::queries::usage::{DeliveryBounds, UsageCustody};
use wyrd_client::usage::{Usage, UsageGranularity, UsageQuery, UsageReport, UsageSource};
use wyrd_server::components::usage::projector::UsageProjector;
use wyrd_spec::DataTenantId;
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

/// The pod's projector.
fn projector(server: &WyrdTestServer) -> UsageProjector {
    UsageProjector::new(
        server.state().clone(),
        server
            .state()
            .postgres
            .operator_pool()
            .expect("the pod owns an operator pool"),
    )
}

/// Publish what the pod accepted and project until `usage` reports
/// `expected` custom-data bytes, then return the report.
///
/// # Panics
/// Panics when the totals do not reach `expected` within the bound, or
/// overshoot it.
async fn project_until(server: &WyrdTestServer, usage: &Usage, expected: u64) -> UsageReport {
    let projector = projector(server);
    for _ in 0..40 {
        server.flush_bifrost().await.expect("accepted rows publish");
        projector.tick().await;
        server.flush_bifrost().await.expect("usage rows publish");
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
/// second projection pass add nothing, stored files are reported apart, the
/// read is tenant-isolated, and a caller without `usage:read` is refused.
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
        "nothing is recorded before projection"
    );
    assert!(before.provisional, "a range reaching now is provisional");
    server.flush_bifrost().await.expect("accepted rows publish");
    let backlog = read(&usage).await;
    assert_eq!(
        custom(&backlog),
        (0, 0),
        "a stalled projector records nothing while appends are acknowledged"
    );
    assert!(
        backlog.freshness.pending_summaries >= 1 && backlog.freshness.oldest_pending_at.is_some(),
        "the unrecorded summary is reported as backlog, not as zero: {:?}",
        backlog.freshness
    );
    assert_eq!(backlog.freshness.last_projected_at, None);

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
    assert!(
        report.storage.stored_bytes > 0,
        "published tables report their stored files"
    );
    assert!(report.storage.measured_at <= Utc::now());

    projector(&server).tick().await;
    server.flush_bifrost().await.expect("usage rows publish");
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
    let theirs = read(&stranger).await;
    assert_eq!(
        (custom(&theirs), theirs.storage.stored_bytes),
        ((0, 0), 0),
        "another tenant never sees this tenant's usage or storage"
    );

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
    let table = register(&server, tenant).await;
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    append_batch(&client, &table, Uuid::now_v7(), &rows())
        .await
        .expect("the rows are accepted");
    server.flush_bifrost().await.expect("accepted rows publish");

    let custody = UsageCustody::new(
        server
            .state()
            .postgres
            .operator_pool()
            .expect("the pod owns an operator pool"),
    );
    let delivery = custody
        .claim(
            tenant,
            DeliveryBounds {
                max_rows: 4_096,
                max_bytes: 1 << 20,
                lease: Duration::from_secs(1),
            },
        )
        .await
        .expect("the claim runs")
        .expect("the published summary is claimed");
    let projector = projector(&server);
    assert!(
        projector.deliver(delivery.clone()).await,
        "the first send is acknowledged"
    );
    assert!(
        projector.deliver(delivery).await,
        "the resend is acknowledged"
    );
    tokio::time::sleep(Duration::from_millis(1_500)).await;

    let report = project_until(&server, &usage, BYTES).await;
    assert_eq!(
        custom(&report),
        (BYTES, 3),
        "a resent and taken-over delivery records its rows once"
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

/// A summary recorded late updates the hour its rows were accepted in.
///
/// Two publications of rows accepted five hours ago arrive one after the
/// other, as after a stalled projector or a recovered pod. Each adds to that
/// original hour's bucket; neither lands in the hour it was recorded.
///
/// # Panics
/// Panics when a contribution cannot be recorded or a total lands in another
/// hour.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Postgres and object storage"]
async fn a_late_summary_updates_its_original_hour() {
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let usage = Usage::connect_with(&endpoint_client(
        &server,
        &tenant_key(&server, tenant).await,
    ))
    .await
    .expect("usage connects");
    let hour = (Utc::now() - chrono::TimeDelta::hours(5))
        .duration_trunc(chrono::TimeDelta::hours(1))
        .expect("the hour truncates");
    let operator = server
        .state()
        .postgres
        .operator_pool()
        .expect("the pod owns an operator pool");
    for (lsn, bytes) in [(1_i64, 40_u64), (2, 2)] {
        sqlx::query(
            "INSERT INTO vala.usage_contributions \
               (data_tenant_id, node_id, writer_epoch, wal_lsn_min, wal_lsn_max, meter_version, entries) \
             VALUES ($1, $2, 1, $3, $3, 1, $4)",
        )
        .bind(tenant.as_uuid())
        .bind(Uuid::now_v7())
        .bind(lsn)
        .bind(serde_json::json!([{
            "hour_start_micros": hour.timestamp_micros(), "source": "custom_data",
            "bytes": bytes, "rows": 1, "objects": 0
        }]))
        .execute(operator.pool())
        .await
        .expect("the late publication's contribution records");
        project_until(&server, &usage, if lsn == 1 { 40 } else { 42 }).await;
    }
    let report = read(&usage).await;
    let buckets = report
        .buckets
        .iter()
        .filter(|bucket| bucket.source == UsageSource::CustomData)
        .map(|bucket| (bucket.start, bucket.bytes, bucket.rows))
        .collect::<Vec<_>>();
    assert_eq!(
        buckets,
        [(hour, 42, 2)],
        "both late summaries add to their original hour"
    );

    server.shutdown().await.expect("the pod stops");
}

/// One usage read issues exactly two Oracle queries, whatever its range,
/// granularity, or number of sources: the grouped sum over the usage table
/// and the one aggregate over the object inventory.
///
/// # Panics
/// Panics when the cluster cannot start, telemetry cannot be read, or a read
/// issues another number of queries.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Postgres and object storage"]
async fn a_read_issues_two_queries_whatever_its_range_or_sources() {
    let cluster = WyrdTestCluster::start_spec(BifrostClusterSpec::one_mixed())
        .await
        .expect("the cluster starts");
    let server = cluster.server(0).expect("the mixed node");
    let tenant = server.data_tenant_id();
    let table = register(server, tenant).await;
    let client = endpoint_client(server, &tenant_key(server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    append_batch(&client, &table, Uuid::now_v7(), &rows())
        .await
        .expect("the rows are accepted");
    project_until(server, &usage, BYTES).await;

    let telemetry = cluster.telemetry();
    let now = Utc::now();
    for (from, granularity) in [
        (now - chrono::TimeDelta::hours(1), UsageGranularity::Hour),
        (now - chrono::TimeDelta::days(30), UsageGranularity::Hour),
        (now - chrono::TimeDelta::days(366), UsageGranularity::Day),
    ] {
        let checkpoint = telemetry.checkpoint().expect("telemetry reads");
        usage
            .read(&UsageQuery {
                from,
                to: now,
                granularity,
            })
            .await
            .expect("the tenant reads its usage");
        let queries: f64 = telemetry
            .delta_since(&checkpoint)
            .expect("telemetry reads")
            .metrics
            .iter()
            .filter(|sample| sample.family == "oracle_query_profiles_total")
            .map(|sample| sample.value)
            .sum();
        assert!(
            (queries - 2.0).abs() < 0.5,
            "a {granularity:?} read from {from} issues two queries, not {queries}"
        );
    }

    cluster.shutdown().await.expect("the cluster stops");
}
