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
use vala_bifrost_redux::catalog::{
    CreateTableRequest, TableRef, reset_cut_reads_for_test, reset_metadata_reads_for_test,
};
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_sql::queries::usage::{DeliveryBounds, UsageCustody};
use wyrd_client::usage::{Usage, UsageGranularity, UsageQuery, UsageReport, UsageSource};
use wyrd_server::components::usage::projector::UsageProjector;
use wyrd_spec::DataTenantId;
use wyrd_testing::WyrdTestServer;
use wyrd_testing::bifrost::{BifrostClusterSpec, WyrdTestCluster};
use wyrd_testing::logs::LogCapture;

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

/// One usage read resolves its SYSTEM principal once, reads its tenant state
/// in one statement, and lists its tables' pointers in one statement without
/// a query cut, whatever its range or the tenant's table count, and reports
/// the same current storage whatever range is selected.
///
/// # Panics
/// Panics when the process already has a global subscriber, the pod cannot
/// start, a read issues another number of those statements or cuts, or
/// current storage changes with the selected range.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Postgres and object storage"]
async fn a_read_resolves_its_principal_state_and_pointers_once() {
    let logs = LogCapture::install_global().expect("the journey owns the process subscriber");
    let server = WyrdTestServer::start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    for index in 0..3 {
        let table = register(&server, tenant).await;
        append_batch(&client, &table, Uuid::now_v7(), &rows())
            .await
            .expect("the rows are accepted");
        if index == 0 {
            project_until(&server, &usage, BYTES).await;
        }
    }
    server.flush_bifrost().await.expect("accepted rows publish");
    read(&usage).await;

    let now = Utc::now();
    let mut stored = Vec::new();
    for (from, granularity) in [
        (now - chrono::TimeDelta::hours(1), UsageGranularity::Hour),
        (now - chrono::TimeDelta::days(366), UsageGranularity::Day),
    ] {
        let start = logs.text().len();
        let report = usage
            .read(&UsageQuery {
                from,
                to: now,
                granularity,
            })
            .await
            .expect("the tenant reads its usage");
        stored.push(report.storage.stored_bytes);
        let text = logs.text();
        let window = &text[start..];
        let count = |needle: &str| window.matches(needle).count();
        assert_eq!(
            count("principal_kind = 'system'"),
            1,
            "a {granularity:?} read resolves its SYSTEM principal once"
        );
        assert_eq!(
            count("summary=\"WITH chosen AS ("),
            1,
            "one statement reads the backlog and retention"
        );
        assert_eq!(
            count("summary=\"SELECT namespace_name, table_name, metadata_location"),
            1,
            "one statement lists every table's pointer"
        );
        assert!(
            count("summary=\"SELECT * FROM vala.oracle_read_table_cut(") <= 2,
            "only the two queries may read a cut; storage reads none"
        );
    }
    assert!(
        stored[0] > 0 && stored[0] == stored[1],
        "current storage is the same whatever range is selected: {stored:?}"
    );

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

/// A delayed original sender's offer counts nothing once another projector
/// took its delivery over, recorded and resolved it, and receipt cleanup
/// removed Scribe's fence.
///
/// The first projector claims under a one-second lease and stalls holding
/// the delivery. The pod's projector takes it over identical, records it, and
/// resolves its custody. After a restart, cleanup removes every usage
/// receipt, as it may once none is unresolved, and the stalled sender finally
/// offers its held body: Scribe appends it again, and the read still counts
/// each delivered delta once by its delivery identity.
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
    let table = register(&server, tenant).await;
    let client = endpoint_client(&server, &tenant_key(&server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    append_batch(&client, &table, Uuid::now_v7(), &rows())
        .await
        .expect("the rows are accepted");
    server.flush_bifrost().await.expect("accepted rows publish");
    let operator = server
        .state()
        .postgres
        .operator_pool()
        .expect("the pod owns an operator pool");
    let stalled = UsageCustody::new(operator.clone())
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
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    server
        .project_usage()
        .await
        .expect("the lapsed delivery is taken over and resolved");
    assert_eq!(custom(&read(&usage).await), (BYTES, 3));
    // A restart retires the Scribe's in-process fences, so the receipts are
    // the only ones left for cleanup to remove.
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
    assert!(
        projector(&server).deliver(stalled).await,
        "the stale offer is appended"
    );
    server
        .flush_bifrost()
        .await
        .expect("the stale offer publishes");
    assert_eq!(
        custom(&read(&usage).await),
        (BYTES, 3),
        "a stale offer after takeover and cleanup records nothing again"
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
/// combines yesterday's two hours into one bucket.
///
/// # Panics
/// Panics when a contribution cannot be recorded, a total lands in another
/// hour or day, or a daily bucket is not the sum of its hours.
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
    let operator = server
        .state()
        .postgres
        .operator_pool()
        .expect("the pod owns an operator pool");
    for (lsn, at, bytes) in [
        (1_i64, yesterday + hour(3), 40_u64),
        (2, yesterday + hour(20), 2),
        (3, before + hour(23), 5),
    ] {
        sqlx::query(
            "INSERT INTO vala.usage_contributions \
               (data_tenant_id, node_id, writer_epoch, wal_lsn_min, wal_lsn_max, meter_version, entries) \
             VALUES ($1, $2, 1, $3, $3, 1, $4)",
        )
        .bind(tenant.as_uuid())
        .bind(Uuid::now_v7())
        .bind(lsn)
        .bind(serde_json::json!([{
            "hour_start_micros": at.timestamp_micros(), "source": "custom_data",
            "bytes": bytes, "rows": 1, "objects": 0
        }]))
        .execute(operator.pool())
        .await
        .expect("the late publication's contribution records");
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

    server.shutdown().await.expect("the pod stops");
}

/// One usage read issues exactly two Oracle queries, whatever its range,
/// granularity, or number of sources: the grouped sum over the usage table
/// and the one aggregate over the object inventory. Its storage measure
/// over several written tables reads their pointers without a cut, so a read
/// takes at most the two queries' cuts however many tables the tenant holds,
/// and a repeated read of unchanged snapshots reads no metadata document
/// again.
///
/// # Panics
/// Panics when the cluster cannot start, telemetry cannot be read, or a read
/// issues another number of queries, cuts, or metadata reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires Postgres and object storage"]
async fn a_read_issues_two_queries_whatever_its_range_or_sources() {
    let cluster = WyrdTestCluster::start_spec(BifrostClusterSpec::one_mixed())
        .await
        .expect("the cluster starts");
    let server = cluster.server(0).expect("the mixed node");
    let tenant = server.data_tenant_id();
    let client = endpoint_client(server, &tenant_key(server, tenant).await);
    let usage = Usage::connect_with(&client).await.expect("usage connects");
    for name in ["usage_read_a", "usage_read_b", "usage_read_c"] {
        let table = register_named(server, tenant, name).await;
        append_batch(&client, &table, Uuid::now_v7(), &rows())
            .await
            .expect("the rows are accepted");
    }
    project_until(server, &usage, 3 * BYTES).await;
    // A first read warms the node's metadata and manifest caches.
    read(&usage).await;

    let telemetry = cluster.telemetry();
    let now = Utc::now();
    for (from, granularity) in [
        (now - chrono::TimeDelta::hours(1), UsageGranularity::Hour),
        (now - chrono::TimeDelta::days(30), UsageGranularity::Hour),
        (now - chrono::TimeDelta::days(366), UsageGranularity::Day),
    ] {
        let checkpoint = telemetry.checkpoint().expect("telemetry reads");
        reset_cut_reads_for_test();
        reset_metadata_reads_for_test();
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
        let cuts = reset_cut_reads_for_test();
        assert!(cuts <= 2, "a read takes at most two cuts, not {cuts}");
        assert_eq!(
            reset_metadata_reads_for_test(),
            0,
            "unchanged snapshots are read from the node's caches"
        );
    }

    cluster.shutdown().await.expect("the cluster stops");
}
