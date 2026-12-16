//! Shared production-harness setup for the Scribe suite.
//!
//! Every test in this binary uses the S9 harness and public routes: a real
//! server, real Postgres, the real object store, the production Scribe service
//! and the production Oracle read path. Nothing here builds a parallel topology
//! or writes a durable row the production path did not produce.

use object_store::ObjectStoreExt as _;
use vala_bifrost_redux::catalog::{CreateTableRequest, TableRef};
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::scribe::geometry::ScribeGeometry;
use vala_bifrost_redux::scribe::telemetry::{ScribeBucketMemorySnapshot, ScribeInspectionSnapshot};
use vala_bifrost_redux::tables::{DomainTable, ObjectsTable};
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::api::{PartitionFieldWire, PartitionTransformWire, PhysicalLayoutWire};
use wyrd_testing::WyrdTestServer;

use arrow::datatypes::{DataType, Field};

/// Starts one bound production server with the default Scribe geometry.
///
/// Bound rather than in-process because every Scribe case here drives public
/// gRPC ingest and the public query route, which need real endpoints.
pub(super) async fn start_scribe_server() -> WyrdTestServer {
    WyrdTestServer::builder()
        .start_bound()
        .await
        .expect("the Scribe production harness starts")
}

/// Starts one bound production server with an explicit Scribe geometry.
///
/// The geometry is the only production control a scaled case may move: it lets
/// a test reach a rotation, a target roll or a residue boundary without writing
/// production-sized data, while every other control stays exactly what
/// production uses.
pub(super) async fn start_scribe_server_with_geometry(geometry: ScribeGeometry) -> WyrdTestServer {
    WyrdTestServer::builder()
        .with_scribe_geometry_for_test(geometry)
        .start_bound()
        .await
        .expect("the Scribe production harness starts with the requested geometry")
}

/// Registers one single-column table for a tenant through the real catalog.
///
/// The table declares no time column, so every row partitions on the
/// `wyrd_ingested_at` Scribe stamps on its request.
///
/// # Panics
///
/// Panics when the catalog refuses the registration.
pub(super) async fn register_table(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    namespace: BifrostNamespace,
    name: &str,
) -> String {
    register(
        server,
        tenant,
        TableRef::new(namespace, name),
        value_schema()
            .fields()
            .iter()
            .map(|field| field.as_ref().clone())
            .collect(),
        None,
    )
    .await;
    format!("{}.{name}", namespace.as_str())
}

/// Registers one table whose rows partition on the caller's own event time.
///
/// The table carries the `value` column plus a non-null [`EVENT_TIME`] column
/// and declares that column as its hourly time column, which is how a case
/// selects the physical partition its rows land in instead of accepting the
/// ingest instant. Rows reach it through [`append_values_at`].
///
/// # Panics
///
/// Panics when the catalog refuses the registration.
pub(super) async fn register_timed_table(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    namespace: BifrostNamespace,
    name: &str,
) -> String {
    register(
        server,
        tenant,
        TableRef::new(namespace, name),
        event_time_schema()
            .fields()
            .iter()
            .map(|field| field.as_ref().clone())
            .collect(),
        Some(timed_layout()),
    )
    .await;
    format!("{}.{name}", namespace.as_str())
}

/// Returns the hourly layout that partitions on [`EVENT_TIME`].
///
/// Every table in this suite that selects its own partitions declares exactly
/// this layout, so a case controls placement only through the value it writes.
pub(super) fn timed_layout() -> PhysicalLayoutWire {
    PhysicalLayoutWire {
        partition_by: vec![PartitionFieldWire::new(
            EVENT_TIME,
            PartitionTransformWire::Hour,
        )],
        time_column: Some(EVENT_TIME.to_owned()),
        sort_keys: Vec::new(),
        bloom_columns: Vec::new(),
    }
}

/// Registers one table for a tenant through the real catalog.
///
/// The single registration path every Scribe fixture shares, so fixtures
/// differ only in their fields and layout.
///
/// # Panics
///
/// Panics when the catalog refuses the registration.
pub(super) async fn register(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    table: TableRef,
    user_fields: Vec<Field>,
    physical_layout: Option<PhysicalLayoutWire>,
) {
    server
        .create_bifrost_table_for_test(CreateTableRequest {
            table,
            user_fields,
            tenant,
            attribution: wyrd_spec::auth::Attribution::unresolved(),
            physical_layout,
        })
        .await
        .expect("the catalog registers the table");
}

/// Builds a unique table name for one case.
pub(super) fn unique_table(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::now_v7().simple())
}

/// Builds one authenticated public SDK client bound to `tenant`.
///
/// Every Scribe case drives ingest and query through the same public routes a
/// real caller uses, so each tenant in a case needs its own service principal
/// and API key rather than a shared fixture credential.
///
/// # Panics
///
/// Panics when the service cannot be bootstrapped or the client cannot be
/// built, as [`endpoint_client`] documents.
pub(super) async fn tenant_client(
    server: &WyrdTestServer,
    tenant: DataTenantId,
) -> wyrd_client::WyrdClient {
    endpoint_client(server, &tenant_key(server, tenant).await)
}

/// Mints one new service principal in `tenant` and returns its API key.
///
/// The principal pair is part of a batch's identity, so a case that resends
/// an acknowledged batch, after a restart or through another pod, builds every
/// client from one key with [`endpoint_client`]; a new principal's resend is a
/// different batch.
///
/// # Panics
///
/// Panics when the service cannot be bootstrapped or returns no API key.
pub(super) async fn tenant_key(
    server: &WyrdTestServer,
    tenant: DataTenantId,
) -> secrecy::SecretString {
    server
        .bootstrap_service_in_tenant(tenant, &unique_table("scribe_client"), &["admin"])
        .await
        .expect("tenant service bootstrap")
        .api_key()
        .expect("service API key")
        .clone()
}

/// Builds one public SDK client that reaches `server`'s endpoints with
/// `api_key`.
///
/// One identity may serve through several pods, so a multi-pod case mints the
/// key once and builds one client per pod endpoint.
///
/// # Panics
///
/// Panics when `server` has no bound gRPC or HTTP URL or the client
/// configuration is refused.
pub(super) fn endpoint_client(
    server: &WyrdTestServer,
    api_key: &secrecy::SecretString,
) -> wyrd_client::WyrdClient {
    wyrd_client::WyrdClient::with_config(wyrd_client::config::ClientConfig {
        grpc: wyrd_client::transport::GrpcConfig {
            endpoint: server.grpc_url().expect("bound gRPC URL"),
            connect_retries: 0,
            ..wyrd_client::transport::GrpcConfig::default()
        },
        http: wyrd_client::transport::HttpConfig {
            base_url: server.base_url().expect("bound HTTP URL").to_owned(),
            ..wyrd_client::transport::HttpConfig::default()
        },
        credential: Some(api_key.clone()),
        ..wyrd_client::config::ClientConfig::default()
    })
    .expect("tenant SDK client")
}

/// Returns the single-column ingress schema `register_table` declares.
pub(super) fn value_schema() -> std::sync::Arc<arrow::datatypes::Schema> {
    std::sync::Arc::new(arrow::datatypes::Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        false,
    )]))
}

/// The user time column [`register_timed_table`] declares.
pub(super) const EVENT_TIME: &str = "event_time";

/// Returns the ingress schema [`register_timed_table`] declares.
///
/// [`EVENT_TIME`] is an ordinary non-null user column that the table names as
/// its time column, so the value a caller writes decides the row's partition.
pub(super) fn event_time_schema() -> std::sync::Arc<arrow::datatypes::Schema> {
    std::sync::Arc::new(arrow::datatypes::Schema::new(vec![
        Field::new("value", DataType::Int64, false),
        event_time_field(),
    ]))
}

/// Returns the non-null microsecond UTC [`EVENT_TIME`] field [`timed_layout`]
/// partitions on.
pub(super) fn event_time_field() -> Field {
    Field::new(
        EVENT_TIME,
        DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, Some("UTC".into())),
        false,
    )
}

/// Encodes one batch as the native Arrow IPC stream public ingest accepts.
pub(super) fn encode_ipc(batch: &arrow::record_batch::RecordBatch) -> Vec<u8> {
    let mut ipc = Vec::new();
    let mut writer = arrow::ipc::writer::StreamWriter::try_new(&mut ipc, batch.schema().as_ref())
        .expect("IPC writer");
    writer.write(batch).expect("IPC batch");
    writer.finish().expect("IPC terminal");
    ipc
}

/// Appends one fixed-identity batch of values through public gRPC ingest.
///
/// Returns the ingest error rather than panicking so pressure, fencing and
/// replay cases can assert on the exact typed refusal a real client receives.
/// Failing to reach the route at all is a harness fault, not a refusal, so
/// connect failures still panic.
///
/// # Errors
///
/// Returns the stable Wyrd error the public ingest route produced.
pub(super) async fn append_values(
    client: &wyrd_client::WyrdClient,
    table: &str,
    batch_id: uuid::Uuid,
    rows: &[i64],
) -> Result<(), wyrd_spec::error::WyrdError> {
    let schema = value_schema();
    let batch = arrow::record_batch::RecordBatch::try_new(
        std::sync::Arc::clone(&schema),
        vec![std::sync::Arc::new(arrow::array::Int64Array::from(
            rows.to_vec(),
        ))],
    )
    .expect("value batch");
    append_batch(client, table, batch_id, &batch).await
}

/// Appends one caller-built batch through public gRPC ingest.
///
/// Fencing cases need to send a batch whose schema is deliberately not the
/// registered one, which the typed helpers cannot express.
///
/// # Errors
///
/// Returns the stable Wyrd error the public ingest route produced.
///
/// # Panics
///
/// Panics when the public ingest transport cannot connect or the batch
/// cannot be IPC-encoded.
pub(super) async fn append_batch(
    client: &wyrd_client::WyrdClient,
    table: &str,
    batch_id: uuid::Uuid,
    batch: &arrow::record_batch::RecordBatch,
) -> Result<(), wyrd_spec::error::WyrdError> {
    wyrd_testing::bifrost::write::RawIngest::connect(client)
        .await
        .expect("public ingest transport connects")
        .insert(table, batch_id, encode_ipc(batch))
        .await
        .map(|_request_id| ())
}

/// [`append_batch`] at a caller-chosen table version, as a writer retrying
/// an accepted batch, or still holding a stale binding, sends it.
///
/// # Errors
///
/// Returns the stable Wyrd error the public ingest route produced.
///
/// # Panics
///
/// Panics when the public ingest transport cannot connect or the batch
/// cannot be IPC-encoded.
pub(super) async fn append_batch_at(
    client: &wyrd_client::WyrdClient,
    table: &str,
    table_version: wyrd_spec::vala::ids::TableVersion,
    batch_id: uuid::Uuid,
    batch: &arrow::record_batch::RecordBatch,
) -> Result<(), wyrd_spec::error::WyrdError> {
    wyrd_testing::bifrost::write::RawIngest::connect(client)
        .await
        .expect("public ingest transport connects")
        .insert_at(table, table_version, batch_id, encode_ipc(batch))
        .await
        .map(|_request_id| ())
}

/// Appends one batch whose rows all carry the caller's chosen event time.
///
/// The table must be one [`register_timed_table`] registered, so the event time
/// decides the hour partition every row lands in.
///
/// # Errors
///
/// Returns the stable Wyrd error the public ingest route produced.
pub(super) async fn append_values_at(
    client: &wyrd_client::WyrdClient,
    table: &str,
    batch_id: uuid::Uuid,
    rows: &[i64],
    event_time: chrono::DateTime<chrono::Utc>,
) -> Result<(), wyrd_spec::error::WyrdError> {
    let schema = event_time_schema();
    let batch = arrow::record_batch::RecordBatch::try_new(
        std::sync::Arc::clone(&schema),
        vec![
            std::sync::Arc::new(arrow::array::Int64Array::from(rows.to_vec())),
            std::sync::Arc::new(
                arrow::array::TimestampMicrosecondArray::from(vec![
                    event_time.timestamp_micros();
                    rows.len()
                ])
                .with_timezone("UTC"),
            ),
        ],
    )
    .expect("event-time batch");
    append_batch(client, table, batch_id, &batch).await
}

/// Reads one table's values back through the public query route.
///
/// Every query reads published and live sources, so a successful terminal is
/// what makes the read an authority check: the answer must come from whichever source currently owns the rows,
/// not from whatever happens to be cheapest.
pub(super) async fn read_values(client: &wyrd_client::WyrdClient, table: &str) -> Vec<i64> {
    read_sql(client, &format!("SELECT value FROM {table}")).await
}

/// Runs one public query and collects its `value` column.
pub(super) async fn read_sql(client: &wyrd_client::WyrdClient, sql: &str) -> Vec<i64> {
    let mut stream = wyrd_client::Bifrost::query_only(client)
        .query(&wyrd_spec::vala::api::BifrostQueryRequest {
            params: Vec::new(),
            sql: sql.to_owned(),
            deadline_ms: Some(120_000),
            profile: false,
            row_limit: None,
        })
        .await
        .unwrap_or_else(|error| panic!("public query `{sql}` starts: {error}"));
    let mut values = Vec::new();
    while let Some(batch) = stream
        .next_batch()
        .await
        .unwrap_or_else(|error| panic!("public query `{sql}` streams: {error}"))
    {
        let column = batch
            .column_by_name("value")
            .expect("query result has a value column")
            .as_any()
            .downcast_ref::<arrow::array::Int64Array>()
            .expect("value column is Int64");
        values.extend(column.values().iter().copied());
    }
    assert_eq!(
        stream.terminal().map(|terminal| terminal.outcome),
        Some(wyrd_spec::vala::api::QueryTerminalOutcome::Success),
        "an authority read of `{sql}` must see every source"
    );
    values
}

/// Returns the sorted values a table currently reads back.
pub(super) async fn sorted_values(client: &wyrd_client::WyrdClient, table: &str) -> Vec<i64> {
    let mut values = read_values(client, table).await;
    values.sort_unstable();
    values
}

/// Counts every published hot object one tenant owns for one table.
pub(super) async fn published_object_count(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    namespace: BifrostNamespace,
    table_name: &str,
) -> usize {
    server
        .published_hot_files_for_test(tenant, namespace.as_str(), table_name)
        .await
        .expect("published hot files are inspectable")
        .len()
}

/// Returns how many rows one tenant's published hot objects account for.
///
/// Row count rather than object count is what proves exactly-once publication:
/// the same rows may legitimately land in one object or several, but the sum
/// must always equal what the client acknowledged.
pub(super) async fn published_rows(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    table_name: &str,
) -> u64 {
    server
        .published_hot_files_for_test(tenant, BifrostNamespace::Datasets.as_str(), table_name)
        .await
        .expect("published hot files are inspectable")
        .iter()
        .map(|file| file.row_count)
        .sum()
}

/// Waits until Scribe's bounded persistence queue has settled.
///
/// The freeze hands generations to the persistence runtime; the staged member
/// exists only once that queue has processed them. Polling the production
/// depth is what makes the following assertions observations of a settled pod
/// rather than of a race.
///
/// # Panics
///
/// Panics when the queue has not drained inside the case deadline.
pub(super) async fn await_persistence_drained(scribe: &vala_bifrost_redux::scribe::ScribeImpl) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while scribe.persistence_queue_depth_for_test() > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "Scribe persistence queue did not drain after the freeze"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// The pod's stable public refusal for capacity it cannot lend right now.
///
/// Shared rather than restated per case: a contention case that matched a
/// different code would silently accept a fault as backpressure.
pub(super) const INGEST_BUSY: &str = "WYRD_VALA_429_INGEST_BUSY";

/// How long one contending append may keep retrying before it counts as stuck.
///
/// The deadline is a diagnostic bound, never an ordering device: no assertion
/// in any case depends on how long a turn took, only on whether every
/// participant eventually got one. A participant that reaches this bound has
/// not lost a race, it has been passed over indefinitely.
const ADMISSION_DEADLINE: std::time::Duration = std::time::Duration::from_mins(1);

/// Longest pause between two retries of a refused append.
///
/// A refusal is a complete public round trip, so retrying in a tight loop makes
/// request throughput an accidental input to a fairness measurement: the
/// participant that happens to be scheduled most often issues the most attempts
/// and records the most refusals. Backing off bounds that, and bounds the load
/// a waiting participant puts on the pod it is waiting for.
const ADMISSION_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_millis(16);

/// Retries one caller-supplied public ingest attempt until the pod admits it.
///
/// This is the bounded waiting rule every contending case shares, factored out
/// so a case that needs to record something at the moment of admission — which
/// table took the turn, which tenant, which ordinal — still waits the same way
/// rather than spinning on its own budget. `send` is called once per attempt
/// and must be a complete public round trip, so the count it returns is the
/// number of times the pod refused before admitting.
///
/// Retries back off geometrically to [`ADMISSION_MAX_BACKOFF`] rather than
/// spinning, and give up at [`ADMISSION_DEADLINE`] with the label and the
/// refusal count in the message. Nothing here measures elapsed time as
/// evidence: the deadline exists only to turn indefinite starvation into a
/// diagnosable failure.
///
/// # Panics
///
/// Panics when the attempt fails for any reason other than capacity pressure,
/// or when it is still refused at [`ADMISSION_DEADLINE`].
pub(super) async fn until_admitted<F, Fut>(label: &str, mut send: F) -> usize
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), wyrd_spec::error::WyrdError>>,
{
    let deadline = tokio::time::Instant::now() + ADMISSION_DEADLINE;
    let mut backoff = std::time::Duration::from_millis(1);
    let mut refusals = 0_usize;
    loop {
        match send().await {
            Ok(()) => return refusals,
            Err(error) if error.code() == INGEST_BUSY => {
                refusals += 1;
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "{label} was refused {refusals} times and never admitted inside \
                     {ADMISSION_DEADLINE:?}; the pod is not rotating its capacity"
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(ADMISSION_MAX_BACKOFF);
            }
            Err(error) => panic!("{label} must be acknowledged: {error:?}"),
        }
    }
}

/// Builds one `bifrost.traces.spans` batch carrying `values` as `duration_nano`.
///
/// The rows come from the canonical `OTLP` span projection rather than
/// hand-assembled columns, so this fixture tracks the ledger's field list
/// automatically and exercises the same nested canonical shape public ingest
/// receives. The cases that send these rows are about how Scribe schedules,
/// stages and publishes the built-in, so every other field is a well-formed
/// constant and only `duration_nano` is compared exactly on read-back.
///
/// # Panics
///
/// Panics when the canonical projection rejects a fixture span.
pub(super) fn span_batch(values: &[i64]) -> arrow::record_batch::RecordBatch {
    use wyrd_tonic::otlp::common::v1::{AnyValue, KeyValue, any_value};
    use wyrd_tonic::otlp::resource::v1::Resource;
    use wyrd_tonic::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span, Status, status};

    // A real span carries attributes. Empty rows would make these rows far
    // cheaper than the traffic the pressure cases mean to generate, so the
    // fixture keeps a realistic per-row payload.
    let attribute = |key: &str, value: &str| KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.to_owned())),
        }),
    };

    let now = u64::try_from(chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)).unwrap_or(0);
    let spans = values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            // A canonical span refuses an all-zero trace or span id, so the
            // fixture keys every identifier off a non-zero base.
            let ordinal = u64::try_from(index).unwrap_or(0).saturating_add(1);
            let mut trace_id = [0_u8; 16];
            trace_id[..8].copy_from_slice(&value.to_be_bytes());
            trace_id[8..].copy_from_slice(&ordinal.to_be_bytes());
            Span {
                trace_id: trace_id.to_vec(),
                span_id: ordinal.to_be_bytes().to_vec(),
                name: "scribe-journey".to_owned(),
                kind: 1,
                start_time_unix_nano: now,
                end_time_unix_nano: now.saturating_add(u64::try_from(*value).unwrap_or(0)),
                status: Some(Status {
                    code: status::StatusCode::Ok.into(),
                    message: "scribe journey fixture completed".to_owned(),
                }),
                attributes: (0..8)
                    .map(|slot| {
                        attribute(
                            &format!("wyrd.journey.attribute.{slot}"),
                            &format!("scribe-journey-value-{value}-{slot}"),
                        )
                    })
                    .collect(),
                ..Span::default()
            }
        })
        .collect();
    let (batch, outcome) = vala_bifrost_redux::tables::traces::project_resource_spans(
        &[ResourceSpans {
            resource: Some(Resource {
                attributes: vec![attribute("service.name", "scribe-journey")],
                ..Resource::default()
            }),
            scope_spans: vec![ScopeSpans {
                spans,
                ..ScopeSpans::default()
            }],
            schema_url: "https://wyrd.test/schemas/scribe-journey".to_owned(),
        }],
        None,
        usize::MAX,
    )
    .expect("span batch");
    assert_eq!(
        outcome.rejected_spans, 0,
        "the journey fixture must project losslessly: {:?}",
        outcome.rejection_message
    );
    batch
}

/// Returns the hour-partition boundary one event time belongs to.
///
/// The default physical layout partitions by hour, so this is the exact
/// `partition.start_utc` the promotion record must carry for rows stamped with
/// `at`.
pub(super) fn hour_start(at: chrono::DateTime<chrono::Utc>) -> chrono::DateTime<chrono::Utc> {
    use chrono::Timelike;
    at.with_minute(0)
        .and_then(|value| value.with_second(0))
        .and_then(|value| value.with_nanosecond(0))
        .expect("an hour boundary is a valid instant")
}

/// Whether the server itself writes `table` beside whatever a journey drives.
///
/// The server runs its own retained-audit publisher on a fixed interval, and it
/// appends `bifrost.system.audit_log` through the same local Scribe as any other
/// writer. Every object a publication commits is recorded as a
/// `bifrost.storage.objects` row staged through that Scribe too. Both are live
/// engine state owned by the server's own schedule, not ownership left behind
/// by the publication a journey drove.
pub(super) fn engine_owned(table: &TableRef) -> bool {
    table.namespace == BifrostNamespace::Audit
        || (table.namespace == BifrostNamespace::Storage && table.name == ObjectsTable::NAME)
}

/// The inspected buckets this journey is answerable for.
///
/// A case proving it returned every byte it borrowed reads past the
/// [`engine_owned`] buckets. Every other bucket still belongs to the journey
/// and is returned intact so a failure names the surviving seal keys.
pub(super) fn journey_buckets(
    snapshot: &ScribeInspectionSnapshot,
) -> Vec<&ScribeBucketMemorySnapshot> {
    snapshot
        .memory_by_bucket
        .iter()
        .filter(|bucket| !engine_owned(&bucket.seal_key.table))
        .collect()
}

/// Opens a published object as its tenant's sealed Vortex run.
///
/// The object is copied out of the server's Bifrost storage to a temporary
/// file, returned beside the run so it outlives every read of it.
///
/// # Panics
///
/// Panics when the object cannot be read or is not a sealed Vortex object of
/// `tenant`.
pub(super) async fn published_run(
    server: &WyrdTestServer,
    tenant: DataTenantId,
    object_key: &str,
) -> (
    vala_bifrost_redux::vortex::SealedRun,
    tempfile::NamedTempFile,
) {
    let bytes = server
        .state()
        .bifrost_storage()
        .expect("the server owns Bifrost storage")
        .objects()
        .get(&object_store::path::Path::from(object_key))
        .await
        .expect("the published object reads")
        .bytes()
        .await
        .expect("the published object body");
    let copy = tempfile::NamedTempFile::new().expect("the object copy opens");
    std::fs::write(copy.path(), &bytes).expect("the object copy writes");
    let run = vala_bifrost_redux::vortex::SealedRun::open(copy.path(), tenant)
        .expect("the published object is a sealed Vortex object");
    (run, copy)
}
