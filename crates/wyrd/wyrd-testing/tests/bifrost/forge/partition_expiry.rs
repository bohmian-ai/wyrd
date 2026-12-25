//! A tenant administrator's table horizon reaches Forge without touching
//! ingest, query or a neighbouring tenant.
//!
//! Two tenants register the same day-partitioned dataset over HTTP and append
//! rows into an old and a recent day. Tenant A's administrator stores a
//! horizon; the leader's production maintenance pass then removes A's old
//! partition from the live snapshot while an admitted append into the same
//! table is held at the Scribe seam and a query runs. Tenant B, with no
//! policy, keeps every row.

use std::collections::BTreeSet;
use std::sync::Arc;

use arrow::array::{Int64Array, TimestampMicrosecondArray};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use arrow::record_batch::RecordBatch;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use bifrost_oracle::catalog::{TableRef, TenantTableBinding};
use bifrost_oracle::namespaces::BifrostNamespace;
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use iceberg::spec::{Literal, PrimitiveLiteral};
use serde_json::{Value, json};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::{
    DataTypeSpec, FieldSpec, PartitionFieldWire, PartitionTransformWire, PhysicalLayoutWire,
    RegisterTableRequest,
};
use wyrd_testing::WyrdTestServer;
use wyrd_testing::bifrost::WyrdTestCluster;

use crate::public_support::{
    JourneyTable, ManagedRow, append_batch, canonical_order, read_managed_rows, tenant_client,
    unique_table,
};

/// Sends one authenticated JSON request and returns its status and body.
///
/// # Panics
/// Panics when the request cannot be built, routed or decoded.
async fn call(
    server: &WyrdTestServer,
    jwt: &str,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
        .expect("request builds");
    let response = server
        .oneshot_authenticated(jwt, request)
        .await
        .expect("the router answers");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("response body");
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("JSON response")
    };
    (status, body)
}

/// A fresh access token for a user of `tenant` holding `roles`.
///
/// # Panics
/// Panics when the user cannot be bootstrapped.
async fn user(server: &WyrdTestServer, tenant: DataTenantId, name: &str, roles: &[&str]) -> String {
    server
        .bootstrap_user_in_tenant(tenant, name, roles)
        .await
        .expect("user bootstraps")
        .jwt()
        .expect("a user carries a token")
        .to_owned()
}

/// Registers `bifrost.datasets.<name>`, partitioned by UTC day of
/// `event_time`, through the public HTTP route.
///
/// # Panics
/// Panics when the registration is refused or the table does not resolve.
async fn register(
    server: &WyrdTestServer,
    jwt: &str,
    tenant: DataTenantId,
    tenant_slug: &str,
    name: &str,
) -> JourneyTable {
    let request = RegisterTableRequest {
        namespace: "bifrost.datasets".to_owned(),
        name: name.to_owned(),
        fields: vec![
            FieldSpec {
                name: "event_time".to_owned(),
                data_type: DataTypeSpec::Timestamp {
                    unit: wyrd_spec::vala::api::TimeUnit::Microsecond,
                    tz: Some("UTC".to_owned()),
                },
                nullable: false,
                metadata: std::collections::BTreeMap::new(),
            },
            FieldSpec {
                name: "value".to_owned(),
                data_type: DataTypeSpec::Int64,
                nullable: false,
                metadata: std::collections::BTreeMap::new(),
            },
        ],
        physical_layout: Some(PhysicalLayoutWire {
            time_column: Some("event_time".to_owned()),
            partition_by: vec![PartitionFieldWire::new(
                "event_time",
                PartitionTransformWire::Day,
            )],
            sort_keys: Vec::new(),
            bloom_columns: Vec::new(),
        }),
        compaction_target_file_size_bytes: None,
        compaction_type: None,
    };
    let (status, body) = call(
        server,
        jwt,
        "POST",
        &format!("/v1/tenants/{tenant_slug}/bifrost/tables"),
        Some(serde_json::to_value(request).expect("request encodes")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "register {name}: {body}");
    JourneyTable {
        qualified: format!("bifrost.datasets.{name}"),
        name: name.to_owned(),
        binding: TenantTableBinding::resolve((
            tenant,
            TableRef::new(BifrostNamespace::Datasets, name),
        ))
        .expect("the registered table resolves"),
    }
}

/// One batch whose rows carry `values`, every one at `at`.
fn batch(at: DateTime<Utc>, values: &[i64]) -> RecordBatch {
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(
                "event_time",
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("value", DataType::Int64, false),
        ])),
        vec![
            Arc::new(
                TimestampMicrosecondArray::from(vec![at.timestamp_micros(); values.len()])
                    .with_timezone("UTC"),
            ),
            Arc::new(Int64Array::from(values.to_vec())),
        ],
    )
    .expect("journey batch")
}

/// The UTC day `days` before today.
fn day(days: i64) -> NaiveDate {
    Utc::now().date_naive() - TimeDelta::days(days)
}

/// Noon of the UTC day `days` before today.
fn noon(days: i64) -> DateTime<Utc> {
    day(days).and_hms_opt(12, 0, 0).expect("noon").and_utc()
}

/// The day-partition value (days since the epoch) of the UTC day `days`
/// before today.
fn day_value(days: i64) -> i64 {
    day(days)
        .signed_duration_since(NaiveDate::from_ymd_opt(1970, 1, 1).expect("epoch"))
        .num_days()
}

/// The canonical paths of `table`'s live data files in its current snapshot.
///
/// # Panics
/// Panics when the table has no snapshot or a manifest cannot be read.
async fn live_files(server: &WyrdTestServer, table: &JourneyTable) -> BTreeSet<String> {
    let loaded = server
        .bifrost_catalog()
        .iceberg_catalog()
        .load_table(&table.binding.table_ident())
        .await
        .expect("the journey table loads");
    let snapshot = loaded
        .metadata()
        .current_snapshot()
        .cloned()
        .expect("the journey table has a snapshot");
    crate::live_rewrite::snapshot_files(&loaded, &snapshot, &table.binding)
        .await
        .data
        .into_keys()
        .collect()
}

/// The day partitions of `table`'s live data files in its current snapshot.
///
/// # Panics
/// Panics when the table, a manifest or a partition value cannot be read.
async fn live_days(server: &WyrdTestServer, table: &JourneyTable) -> BTreeSet<i64> {
    let loaded = server
        .bifrost_catalog()
        .iceberg_catalog()
        .load_table(&table.binding.table_ident())
        .await
        .expect("the journey table loads");
    let Some(snapshot) = loaded.metadata().current_snapshot().cloned() else {
        return BTreeSet::new();
    };
    crate::live_rewrite::snapshot_files(&loaded, &snapshot, &table.binding)
        .await
        .data
        .values()
        .map(|file| match file.partition.fields().first() {
            Some(Some(Literal::Primitive(PrimitiveLiteral::Int(day)))) => i64::from(*day),
            other => panic!("a day partition value, not {other:?}"),
        })
        .collect()
}

/// Appends `batch` into `table` through public ingest and publishes it.
///
/// # Panics
/// Panics when the append is refused or the flush fails.
async fn append(
    server: &WyrdTestServer,
    client: &wyrd_client::WyrdClient,
    table: &JourneyTable,
    batch: &RecordBatch,
) -> Vec<ManagedRow> {
    let rows = append_batch(client, &table.qualified, uuid::Uuid::now_v7(), batch).await;
    server.flush_bifrost().await.expect("the batch publishes");
    rows
}

/// A tenant admin's horizon removes only that tenant's old partitions in
/// background maintenance, while an admitted append is held and a query runs
/// (REQ-031, S03a).
///
/// Both tenants hold rows three days and one day old in identical tables;
/// tenant A stores a two-day horizon over HTTP. With an append into A's table
/// held at the Scribe seam, the leader's maintenance pass completes, a query
/// is admitted and answers, and only A's three-day-old partition leaves the
/// live snapshot. The held append then acknowledges and is read back, and
/// A's accepted ingress only grew by it: expiry refunds none. Tenant B
/// is unchanged, and a principal without tenant-admin authority is refused,
/// audited and leaves the policy as stored.
///
/// # Panics
/// Panics when the pod cannot start, a public call fails or is not refused as
/// expected, a live partition set, public read or accepted ingress differs,
/// or the denial is not retained in the audit log.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn tenant_horizon_expires_old_partitions_while_ingest_and_query_continue() {
    let cluster = WyrdTestCluster::start_with_embedded_forge_observer()
        .await
        .expect("one bound embedded Bifrost pod starts");
    cluster.lead_forge_for_test().await;
    let observer = cluster
        .forge_completion_observer()
        .expect("the journey pod carries a Forge completion observer");
    let server = cluster.server(0).expect("the embedded pod is running");
    let tenant_a = cluster.data_tenant_id();
    let tenant_a_slug = server.pg_fixture().tenant_slug().to_owned();
    let tenant_b_slug = unique_table("expiry_tenant_b");
    let tenant_b = server
        .seed_tenant(&tenant_b_slug)
        .await
        .expect("the second tenant seeds");
    let admin_a = user(server, tenant_a, "expiry-admin-a", &["admin"]).await;
    let admin_b = user(server, tenant_b, "expiry-admin-b", &["admin"]).await;
    let name = unique_table("expiring_events");
    let table_a = register(server, &admin_a, tenant_a, &tenant_a_slug, &name).await;
    let table_b = register(server, &admin_b, tenant_b, &tenant_b_slug, &name).await;
    let client_a = tenant_client(server, tenant_a).await;
    let client_b = tenant_client(server, tenant_b).await;

    let old_a = append(server, &client_a, &table_a, &batch(noon(3), &[1, 2, 3])).await;
    let recent_a = append(server, &client_a, &table_a, &batch(noon(1), &[10, 11])).await;
    let mut rows_b = append(server, &client_b, &table_b, &batch(noon(3), &[1, 2, 3])).await;
    rows_b.extend(append(server, &client_b, &table_b, &batch(noon(1), &[10, 11])).await);
    let rows_b = canonical_order(rows_b);
    crate::live_rewrite::drain_forge_backlog(&cluster, &observer, &[tenant_a, tenant_b]).await;
    let both_days = BTreeSet::from([day_value(3), day_value(1)]);
    assert_eq!(live_days(server, &table_a).await, both_days, "A promoted");
    assert_eq!(live_days(server, &table_b).await, both_days, "B promoted");
    let mut all_a = old_a.clone();
    all_a.extend(recent_a.iter().copied());
    assert_eq!(
        read_managed_rows(&client_a, &table_a.qualified).await,
        canonical_order(all_a)
    );
    server
        .project_usage()
        .await
        .expect("A's accepted rows are recorded");
    let (accepted, _) = usage_on(server, &admin_a, Utc::now()).await;
    assert!(accepted > 0, "A's appends are accepted ingress");

    let policy_uri =
        format!("/v1/tenants/test-tenant-1/bifrost/tables/bifrost.datasets/{name}/expiration");
    let horizon = json!({ "amount": 2, "unit": "days" });
    let (status, stored) = call(
        server,
        &admin_a,
        "PUT",
        &policy_uri,
        Some(json!({ "horizon": horizon })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    assert_eq!(stored["effective"], horizon);

    // Hold an admitted append into A's table at the Scribe seam for the whole
    // maintenance pass and query.
    let stall = server
        .stall_next_bifrost_write_into(&table_a.qualified)
        .expect("the pod owns Scribe");
    let held = tokio::spawn({
        let client = tenant_client(server, tenant_a).await;
        let qualified = table_a.qualified.clone();
        async move {
            append_batch(
                &client,
                &qualified,
                uuid::Uuid::now_v7(),
                &batch(Utc::now(), &[100, 101]),
            )
            .await
        }
    });
    stall.wait_entered().await;

    let passes = server.completed_forge_scheduler_passes_for_test();
    server.request_forge_maintenance_pass_for_test();
    server
        .wait_for_forge_scheduler_passes_for_test(passes + 1)
        .await;
    assert!(
        !held.is_finished(),
        "the maintenance pass completed while the append was still held"
    );
    assert_eq!(
        read_managed_rows(&client_a, &table_a.qualified).await,
        canonical_order(recent_a.clone()),
        "a query admitted during the held append reads only A's unexpired rows"
    );
    assert_eq!(
        live_days(server, &table_a).await,
        BTreeSet::from([day_value(1)]),
        "only A's partition older than the horizon left the live snapshot"
    );
    assert_eq!(
        live_days(server, &table_b).await,
        both_days,
        "B has no policy"
    );
    assert_eq!(
        read_managed_rows(&client_b, &table_b.qualified).await,
        rows_b,
        "B keeps every row"
    );

    stall.release();
    let appended = held.await.expect("the held append joins");
    server.flush_bifrost().await.expect("the append publishes");
    let mut expected_a = recent_a;
    expected_a.extend(appended);
    assert_eq!(
        read_managed_rows(&client_a, &table_a.qualified).await,
        canonical_order(expected_a),
        "the held append acknowledged and survives"
    );
    server
        .project_usage()
        .await
        .expect("pending summaries are recorded");
    assert_eq!(
        usage_on(server, &admin_a, Utc::now()).await.0,
        accepted / 5 * 7,
        "expiry refunds none of A's five earlier rows and the two held rows add theirs"
    );

    let viewer = user(server, tenant_a, "expiry-viewer-a", &[]).await;
    let (status, refused) = call(
        server,
        &viewer,
        "PUT",
        &policy_uri,
        Some(json!({ "horizon": { "amount": 1, "unit": "days" } })),
    )
    .await;
    assert_eq!(
        (status, refused["code"].as_str()),
        (
            StatusCode::FORBIDDEN,
            Some("WYRD_PERMISSION_403_DENIED_RBAC")
        ),
        "{refused}"
    );
    let (status, after) = call(server, &admin_a, "GET", &policy_uri, None).await;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert_eq!(
        after["policy"], stored["policy"],
        "the refusal changed nothing"
    );
    server
        .await_retained_audit_count(
            tenant_a,
            &format!(
                "operation = 'bifrost.expiration.put' AND resource = '{}' AND outcome = 'denied'",
                table_a.qualified
            ),
            1,
        )
        .await
        .expect("the denial is retained in A's audit log");
}

/// Query history expires physically after the deployment's configured
/// history window, never the compiled seven-day default (REQ-026, S02b).
///
/// The pod is configured with a ten-day `query_profile_retention_days`.
/// Profiles recorded twelve, eight and one day ago are published; the
/// tenant's expiration view reports the deployment-owned ten-day horizon. The
/// leader's maintenance pass then removes only the twelve-day partition from
/// the live snapshot, keeping the eight-day one a seven-day default would
/// remove, and the surviving data files are the same objects: the removal is
/// a metadata-only commit that rewrote nothing.
///
/// # Panics
/// Panics when the pod cannot start, a profile cannot be staged or published,
/// the view or the live partition set differs, or a surviving file changed.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn query_history_expires_after_the_configured_window() {
    use bifrost_oracle::tables::audit::stage_query_profile;
    use bifrost_oracle::tables::{DomainTable, QueryProfilesTable};
    use wyrd_server_outbox::scribe_outbox::ScribeWrite;
    use wyrd_spec::auth::Attribution;
    use wyrd_spec::request_id::RequestId;
    use wyrd_spec::vala::api::{QueryClass, QueryTerminalOutcome};
    use wyrd_spec::vala::query_profile::{
        QUERY_EXECUTION_PROFILE_VERSION, QueryExecutionProfile, QueryProfileCompleteness,
        QueryProfileCoverage,
    };
    use wyrd_testing::bifrost::BifrostClusterSpec;

    let window_days = 10;
    let spec = BifrostClusterSpec::one_mixed().with_oracle_runtime_for_test(
        wyrd_server_bifrost::config::OracleRuntimeConfig {
            query_profile_retention_days: window_days,
            ..wyrd_server_bifrost::config::OracleRuntimeConfig::default()
        },
    );
    let cluster = WyrdTestCluster::start_spec_with_forge_completion_observer(spec)
        .await
        .expect("one bound embedded Bifrost pod starts");
    cluster.lead_forge_for_test().await;
    let observer = cluster
        .forge_completion_observer()
        .expect("the journey pod carries a Forge completion observer");
    let server = cluster.server(0).expect("the embedded pod is running");
    let tenant = cluster.data_tenant_id();
    let table = JourneyTable {
        qualified: "bifrost.system.query_profiles".to_owned(),
        name: QueryProfilesTable::NAME.to_owned(),
        binding: TenantTableBinding::resolve((
            tenant,
            TableRef::new(BifrostNamespace::Audit, QueryProfilesTable::NAME),
        ))
        .expect("query history resolves"),
    };

    for days in [12, 8, 1] {
        let profile = QueryExecutionProfile {
            version: QUERY_EXECUTION_PROFILE_VERSION,
            request_id: RequestId::now_v7(),
            query_class: QueryClass::Interactive,
            outcome: QueryTerminalOutcome::Success,
            wall_time_ns: 1_000,
            phases: Vec::new(),
            stages: Vec::new(),
            nodes: Vec::new(),
            edges: Vec::new(),
            coverage: QueryProfileCoverage {
                metrics: QueryProfileCompleteness::Unavailable,
                gaps: Vec::new(),
                truncated_nodes: 0,
            },
            source_permissions: Vec::new(),
        };
        let row = stage_query_profile(&profile, Attribution::unresolved(), noon(days))
            .expect("the profile stages");
        server
            .state()
            .bifrost
            .scribe_outbox()
            .stage(tenant, ScribeWrite::QueryProfile(Some(row)));
        server.flush_bifrost().await.expect("the profile publishes");
    }
    crate::live_rewrite::drain_forge_backlog(&cluster, &observer, &[tenant]).await;
    assert_eq!(
        live_days(server, &table).await,
        BTreeSet::from([day_value(12), day_value(8), day_value(1)]),
        "every recorded day is published"
    );

    let admin = user(server, tenant, "history-expiry-admin", &["admin"]).await;
    let (status, view) = call(
        server,
        &admin,
        "GET",
        "/v1/tenants/test-tenant-1/bifrost/tables/bifrost.system/query_profiles/expiration",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["owner"], "deployment", "{view}");
    assert_eq!(
        view["effective"],
        json!({ "amount": window_days, "unit": "days" }),
        "the view reports the configured window: {view}"
    );

    let before = live_files(server, &table).await;
    let passes = server.completed_forge_scheduler_passes_for_test();
    server.request_forge_maintenance_pass_for_test();
    server
        .wait_for_forge_scheduler_passes_for_test(passes + 1)
        .await;
    assert_eq!(
        live_days(server, &table).await,
        BTreeSet::from([day_value(8), day_value(1)]),
        "only the partition older than the configured window expired"
    );
    let after = live_files(server, &table).await;
    assert!(
        after.is_subset(&before) && after.len() < before.len(),
        "the expiry removed files and wrote none: before {before:?}, after {after:?}"
    );
}

/// One safe server diagnostic: a root `request` span of `trace` stamped
/// with the writer's replica identity, `age` before now.
fn diagnostic_span(trace: [u8; 16], age: TimeDelta) -> wyrd_tonic::otlp::trace::v1::ResourceSpans {
    use wyrd_spec::platform_telemetry::{
        RESOURCE_REPLICA, RESOURCE_ROLE, RESOURCE_SERVICE_NAME, RESOURCE_SERVICE_VERSION,
        SERVER_SERVICE_NAME,
    };
    use wyrd_tonic::otlp::common::v1::{AnyValue, KeyValue, any_value};
    use wyrd_tonic::otlp::resource::v1::Resource;
    use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};
    let text = |key: &str, value: &str| KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.to_owned())),
        }),
    };
    let start = Utc::now() - age;
    let nanos = |at: DateTime<Utc>| {
        u64::try_from(at.timestamp_nanos_opt().expect("in range")).expect("after the epoch")
    };
    ResourceSpans {
        resource: Some(Resource {
            attributes: vec![
                text(RESOURCE_SERVICE_NAME, SERVER_SERVICE_NAME),
                text(RESOURCE_SERVICE_VERSION, env!("CARGO_PKG_VERSION")),
                text(RESOURCE_REPLICA, &uuid::Uuid::now_v7().to_string()),
                text(RESOURCE_ROLE, "combined"),
            ],
            ..Resource::default()
        }),
        scope_spans: vec![ScopeSpans {
            spans: vec![Span {
                trace_id: trace.to_vec(),
                span_id: trace[..8].to_vec(),
                name: "request".to_owned(),
                start_time_unix_nano: nanos(start),
                end_time_unix_nano: nanos(start + TimeDelta::milliseconds(5)),
                ..Span::default()
            }],
            ..ScopeSpans::default()
        }],
        ..ResourceSpans::default()
    }
}

/// The hour partitions (hours since the epoch) of `binding`'s live data
/// files in its current snapshot.
///
/// # Panics
/// Panics when the table, a manifest or a partition value cannot be read.
async fn live_hours(server: &WyrdTestServer, binding: &TenantTableBinding) -> BTreeSet<i64> {
    let loaded = server
        .bifrost_catalog()
        .iceberg_catalog()
        .load_table(&binding.table_ident())
        .await
        .expect("the spans table loads");
    let Some(snapshot) = loaded.metadata().current_snapshot().cloned() else {
        return BTreeSet::new();
    };
    crate::live_rewrite::snapshot_files(&loaded, &snapshot, binding)
        .await
        .data
        .values()
        .map(|file| match file.partition.fields().first() {
            Some(Some(Literal::Primitive(PrimitiveLiteral::Int(hour)))) => i64::from(*hour),
            other => panic!("an hour partition value, not {other:?}"),
        })
        .collect()
}

/// The hour partition value of the instant `age` before now.
fn hour_value(age: TimeDelta) -> i64 {
    (Utc::now() - age).timestamp().div_euclid(3_600)
}

/// Private platform diagnostics expire under their fixed deployment horizon
/// while a tenant's spans of the same age stay (REQ-023, REQ-031; TASK-006
/// S01b).
///
/// The system owner's `bifrost.traces.spans` holds one diagnostic nine days
/// old and one an hour old; the tenant's own `bifrost.traces.spans` holds a
/// span nine days old. Before maintenance the old diagnostic is still stored
/// but the platform read already answers not found, because reads see only
/// the seven-day window. The leader's production maintenance pass, with no
/// policy row anywhere, then removes the old diagnostic's partition from the
/// live snapshot; the recent diagnostic stays readable and the tenant's old
/// span stays stored. A tenant administrator cannot change the tenant's own
/// spans' retention, which stays `retained`.
///
/// # Panics
/// Panics when the pod cannot start, a write or read fails, or a live
/// partition set or platform answer differs.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn platform_diagnostics_expire_under_their_deployment_horizon() {
    use wyrd_client::platform::Platform;
    use wyrd_spec::vala::ids::TraceId;

    let cluster = WyrdTestCluster::start_with_embedded_forge_observer()
        .await
        .expect("one bound embedded Bifrost pod starts");
    cluster.lead_forge_for_test().await;
    let observer = cluster
        .forge_completion_observer()
        .expect("the journey pod carries a Forge completion observer");
    let server = cluster.server(0).expect("the embedded pod is running");
    let tenant = cluster.data_tenant_id();
    let system = DataTenantId::SYSTEM_OWNER;
    for owner in [system, tenant] {
        server
            .ensure_traces_spans_table_for_test(owner)
            .await
            .expect("the spans table provisions");
    }
    let spans = |owner| {
        TenantTableBinding::resolve((owner, TableRef::new(BifrostNamespace::Traces, "spans")))
            .expect("the spans binding resolves")
    };
    let (diagnostics, tenant_spans) = (spans(system), spans(tenant));

    let old = TimeDelta::days(9);
    let recent = TimeDelta::hours(1);
    let (old_trace, recent_trace, tenant_trace) = ([0x11; 16], [0x22; 16], [0x33; 16]);
    server.stage_server_spans_for_test(system, diagnostic_span(old_trace, old));
    server.stage_server_spans_for_test(system, diagnostic_span(recent_trace, recent));
    server.stage_server_spans_for_test(tenant, diagnostic_span(tenant_trace, old));
    server.flush_bifrost().await.expect("the spans publish");
    crate::live_rewrite::drain_forge_backlog(&cluster, &observer, &[system, tenant]).await;
    assert_eq!(
        live_hours(server, &diagnostics).await,
        BTreeSet::from([hour_value(old), hour_value(recent)]),
        "both diagnostics are stored"
    );
    assert_eq!(
        live_hours(server, &tenant_spans).await,
        BTreeSet::from([hour_value(old)]),
        "the tenant's old span is stored"
    );

    let root = server
        .initialize_platform_root()
        .await
        .expect("the platform root initializes");
    let platform = Platform::connect_with(&crate::public_support::client_with(server, root))
        .await
        .expect("a platform session");
    let trace = |bytes: [u8; 16]| TraceId::from_bytes(bytes).expect("a trace id");
    let read = |bytes| {
        let platform = &platform;
        async move { platform.server_trace(&trace(bytes), None).await }
    };
    assert_eq!(
        read(recent_trace)
            .await
            .expect("recent is readable")
            .spans
            .len(),
        1,
        "the recent diagnostic is a readable trace"
    );
    let not_found = |answer: Result<_, wyrd_spec::error::WyrdError>| matches!(answer, Err(error) if error.problem().code == "WYRD_SPEC_404_NOT_FOUND");
    assert!(
        not_found(read(old_trace).await),
        "a stored diagnostic past the window already reads as not found"
    );

    let passes = server.completed_forge_scheduler_passes_for_test();
    server.request_forge_maintenance_pass_for_test();
    server
        .wait_for_forge_scheduler_passes_for_test(passes + 1)
        .await;
    assert_eq!(
        live_hours(server, &diagnostics).await,
        BTreeSet::from([hour_value(recent)]),
        "only the partition older than seven days left the live snapshot"
    );
    assert_eq!(
        live_hours(server, &tenant_spans).await,
        BTreeSet::from([hour_value(old)]),
        "the tenant's spans keep their own retention"
    );
    assert!(
        not_found(read(old_trace).await),
        "an expired trace reads as not found"
    );
    assert_eq!(
        read(recent_trace).await.expect("recent stays").spans.len(),
        1
    );

    let admin = user(server, tenant, "spans-admin", &["admin"]).await;
    let (status, view) = call(
        server,
        &admin,
        "GET",
        "/v1/tenants/test-tenant-1/bifrost/tables/bifrost.traces/spans/expiration",
        None,
    )
    .await;
    assert_eq!(
        (status, view["code"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("WYRD_VALA_400_EXPIRATION_NOT_SUPPORTED")
        ),
        "a tenant's own spans stay retained and accept no horizon: {view}"
    );
}

/// Records one `custom_data` usage summary of `bytes` for the hour `at` in
/// `tenant`'s accounting, as a late publication would, and projects it.
///
/// # Panics
/// Panics when the contribution cannot be inserted or projected.
async fn record_usage(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    at: DateTime<Utc>,
    bytes: u64,
) {
    use bifrost_oracle::usage::{UsageEmitter as _, UsageEntry, UsageSummary};
    use wyrd_server_outbox::usage::ScribeUsageEmitter;
    use wyrd_spec::usage::{USAGE_METER_VERSION, UsageSource};
    let emitter = ScribeUsageEmitter::new(Arc::clone(server.state().bifrost.scribe_outbox()));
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
    emitter
        .emit(tenant, uuid::Uuid::now_v7(), &summary)
        .await
        .expect("usage summary emits directly");
    server
        .project_usage()
        .await
        .expect("the summary is recorded");
}

/// The tenant's `custom_data` bytes over the UTC day holding `at`, read over
/// HTTP by `jwt`, and the report's `retained_from`.
///
/// # Panics
/// Panics when the read is refused or its body is malformed.
async fn usage_on(server: &WyrdTestServer, jwt: &str, at: DateTime<Utc>) -> (u64, NaiveDate) {
    let from = at.date_naive();
    let uri = format!(
        "/v1/tenants/test-tenant-1/usage?from={from}T00:00:00Z&to={}T00:00:00Z",
        from + TimeDelta::days(1)
    );
    let (status, report) = call(server, jwt, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{report}");
    let bytes = report["totals"]
        .as_array()
        .expect("totals")
        .iter()
        .find(|total| total["source"] == "custom_data")
        .and_then(|total| total["bytes"].as_u64())
        .expect("a custom_data total");
    let retained_from = report["retained_from"]
        .as_str()
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .expect("retained_from")
        .date_naive();
    (bytes, retained_from)
}

/// The UTC day `months` calendar months before now.
fn months_ago(months: u32) -> NaiveDate {
    Utc::now()
        .checked_sub_months(chrono::Months::new(months))
        .expect("the instant is representable")
        .date_naive()
}

/// Usage history keeps 13 calendar months by default, longer by a tenant's
/// policy, never shorter, and Forge expires its old partitions (REQ-016
/// through REQ-031).
///
/// One hour of usage 14 months old and one a day old are recorded and
/// promoted. With no policy the read serves from the day 13 months back, so
/// the old hour is not served. A 12-month horizon is refused below the
/// minimum; a 24-month one serves the old hour again, read exactly. Once the
/// policy is cleared, the leader's maintenance pass expires the old
/// partition: storing 24 months again no longer finds it, while the recent
/// hour still reads exactly.
///
/// # Panics
/// Panics when the pod cannot start, a call is not answered as expected, or a
/// read differs.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn usage_history_keeps_thirteen_months_by_default_and_longer_by_policy() {
    let cluster = WyrdTestCluster::start_with_embedded_forge_observer()
        .await
        .expect("one bound embedded Bifrost pod starts");
    cluster.lead_forge_for_test().await;
    let observer = cluster
        .forge_completion_observer()
        .expect("the journey pod carries a Forge completion observer");
    let server = cluster.server(0).expect("the embedded pod is running");
    let tenant = cluster.data_tenant_id();
    let admin = user(server, tenant, "usage-retention-admin", &["admin"]).await;
    let hour = |at: DateTime<Utc>| {
        chrono::DurationRound::duration_trunc(at, TimeDelta::hours(1)).expect("the hour truncates")
    };
    let old = hour(
        Utc::now()
            .checked_sub_months(chrono::Months::new(14))
            .expect("the instant is representable"),
    );
    let recent = hour(Utc::now() - TimeDelta::days(1));
    record_usage(server, tenant, old, 40).await;
    record_usage(server, tenant, recent, 2).await;
    crate::live_rewrite::drain_forge_backlog(&cluster, &observer, &[tenant]).await;

    let before = months_ago(13);
    let (bytes, retained_from) = usage_on(server, &admin, old).await;
    assert!(
        retained_from == before || retained_from == months_ago(13),
        "no policy serves from the day 13 months back, not {retained_from}"
    );
    assert_eq!(
        bytes, 0,
        "the 14-month-old hour is past the default history"
    );
    assert_eq!(usage_on(server, &admin, recent).await.0, 2);

    let policy_uri =
        "/v1/tenants/test-tenant-1/bifrost/tables/bifrost.system/usage_hourly/expiration";
    let (status, refused) = call(
        server,
        &admin,
        "PUT",
        policy_uri,
        Some(json!({ "horizon": { "amount": 12, "unit": "months" } })),
    )
    .await;
    assert_eq!(
        (status, refused["code"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("WYRD_VALA_400_EXPIRATION_BELOW_MINIMUM")
        ),
        "{refused}"
    );
    let longer = json!({ "horizon": { "amount": 24, "unit": "months" } });
    let (status, stored) = call(server, &admin, "PUT", policy_uri, Some(longer.clone())).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    let (bytes, retained_from) = usage_on(server, &admin, old).await;
    assert!(
        retained_from <= months_ago(24),
        "a 24-month policy serves from 24 months back, not {retained_from}"
    );
    assert_eq!(bytes, 40, "longer history serves the old hour exactly");

    let (status, cleared) = call(server, &admin, "DELETE", policy_uri, None).await;
    assert!(status.is_success(), "{cleared}");
    let passes = server.completed_forge_scheduler_passes_for_test();
    server.request_forge_maintenance_pass_for_test();
    server
        .wait_for_forge_scheduler_passes_for_test(passes + 1)
        .await;
    let (status, stored) = call(server, &admin, "PUT", policy_uri, Some(longer)).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    assert_eq!(
        usage_on(server, &admin, old).await.0,
        0,
        "the default history's maintenance pass expired the old partition"
    );
    assert_eq!(
        usage_on(server, &admin, recent).await.0,
        2,
        "the recent hour is retained"
    );
}
