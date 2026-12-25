//! The Scribe write/flush/read user journey.

use std::sync::Arc;

use arrow::array::{Array, Int64Array};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use bifrost_oracle::namespaces::BifrostNamespace;
use url::Url;
use wyrd_client::config::ClientConfig;
use wyrd_client::transport::{GrpcConfig, HttpConfig};
use wyrd_spec::vala::api::BifrostQueryRequest;
use wyrd_testing::bifrost::revisions::{
    COMPOSITE_HOUR_MICROS, COMPOSITE_ROWS, composite_batch, composite_first_hour_micros,
    register_composite_table, shifted,
};
use wyrd_testing::bifrost::telemetry::BifrostMetricKind;
use wyrd_testing::bifrost::{
    BifrostClusterSpec, ScribeCacheMode, ScribeProductionEvidenceV1, ScribeProductionWorkloadV1,
    ScribePublishedHotFileV1, WyrdTestCluster, shared_process_telemetry_for_test,
};

use super::support::{
    append_values, endpoint_client, published_rows, read_values, register_table, sorted_values,
    start_scribe_server, tenant_client, tenant_key, unique_table, value_schema,
};

/// The complete client-to-server Scribe contract, end to end.
///
/// This is the whole path a real caller takes, in the order a real caller takes
/// it: public registration, public append with a durable acknowledgment, the
/// freeze and the publication that move those rows between authoritative
/// sources, a strict public read at each of them, a replayed identical batch
/// that must not duplicate a row, a pod restart that must recover the same rows
/// under the same identities, and a terminal drain that must leak no ownership.
///
/// The record drives all of it and the comparator judges all of it. Everything
/// this journey asserts is a normative field of the canonical record, so a
/// consumer that runs the same bytes is held to the same contract; a hand
/// written epilogue here would be a second, weaker contract that only this file
/// enforces.
///
/// The record is serialized once, hashed, and re-read from those exact bytes,
/// so a field that only exists in this process cannot become part of the
/// contract and the bytes Forge and the cache task later run are provably the
/// bytes this journey ran.
///
/// The pod runs inside a one-node cluster because the last two boundaries need
/// a pod that can be stopped and started again on its retained roots, and the
/// runner takes the cluster because the record's terminal operation destroys
/// it.
///
/// # Panics
///
/// Panics when the record does not survive its wire form, or when the run does
/// not satisfy every normative field of the record: its six lifecycle
/// boundaries in order, its acknowledged-row counts, its read-back digest, the
/// publication each boundary is defined by, the recovery evidence at the
/// restart boundary, and the drain evidence at the terminal one.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn scribe_write_flush_read_user_journey() {
    let canonical = ScribeProductionWorkloadV1::canonical();
    let bytes = serde_json::to_vec(&canonical).expect("the canonical record serializes");
    let digest = wyrd_testing::bifrost::scribe_workload_digest(&bytes);
    let workload: ScribeProductionWorkloadV1 =
        serde_json::from_slice(&bytes).expect("the canonical record deserializes");
    assert_eq!(workload, canonical, "the handoff must be lossless");
    assert_eq!(
        wyrd_testing::bifrost::scribe_workload_digest(
            &serde_json::to_vec(&workload).expect("the round-tripped record re-serializes")
        ),
        digest,
        "the record's wire bytes must be stable across the round trip that consumers repeat"
    );

    let cached: ScribeProductionWorkloadV1 =
        serde_json::from_slice(&bytes).expect("the same bytes deserialize for the second run");

    let cluster = WyrdTestCluster::start_spec(
        BifrostClusterSpec::one_mixed().with_metadata_cache_mode(ScribeCacheMode::Disabled),
    )
    .await
    .expect("the one-pod mixed cluster starts with the cache disabled");
    assert_empty_table_reads_cleanly(cluster.server(0).expect("the mixed pod is running")).await;
    assert_canonical_genai_span_is_tenant_isolated(
        cluster.server(0).expect("the mixed pod is running"),
    )
    .await;
    let uncached_run =
        Box::pin(cluster.run_scribe_production_workload(&workload, ScribeCacheMode::Disabled))
            .await
            .expect("the production workload runs on public routes with the cache disabled");
    uncached_run
        .evidence
        .assert_matches(&workload, ScribeCacheMode::Disabled)
        .expect("the uncached run satisfies every normative field of the record");

    let cached_cluster = WyrdTestCluster::start_spec(
        BifrostClusterSpec::one_mixed().with_metadata_cache_mode(ScribeCacheMode::Enabled),
    )
    .await
    .expect("a fresh one-pod mixed cluster starts with the cache enabled");
    let cached_run =
        Box::pin(cached_cluster.run_scribe_production_workload(&cached, ScribeCacheMode::Enabled))
            .await
            .expect("the same record runs on public routes with the cache enabled");
    cached_run
        .evidence
        .assert_matches(&cached, ScribeCacheMode::Enabled)
        .expect("the cached run satisfies every normative field of the record");

    assert_parity(&uncached_run.evidence, &cached_run.evidence);
}

/// One complete GenAI span survives this pod's write/flush/read path, and is
/// visible only inside the tenant that wrote it.
///
/// The canonical span ledger is a server-owned built-in, so the pod provisions
/// it and the fixture then uses the only door a caller has: the table's own
/// published description, one public Arrow batch write, the pod's own Scribe
/// publication, and a public read. A second active tenant
/// provisions the same ledger and reads the same scope, which must return
/// nothing — the ledger is shared by name, never by content.
///
/// # Panics
///
/// Panics when provisioning, describe, the write, the publication, or either
/// read fails, or when the readback is not exactly the span that was written.
async fn assert_canonical_genai_span_is_tenant_isolated(server: &wyrd_testing::WyrdTestServer) {
    use wyrd_testing::bifrost::canonical_signals as fixture;

    /// The fixed event-time anchor every canonical fixture row is written at.
    const ANCHOR: i64 = 1_760_000_000_000_000_000;
    /// The canonical span ledger both tenants provision and read.
    const SPANS: &str = "bifrost.traces.spans";

    let tenant = server.data_tenant_id();
    server
        .ensure_builtin_table_for_test(tenant, "traces", "spans")
        .await
        .expect("the canonical span ledger is provisioned for the writing tenant");
    let writer = tenant_writer(server, tenant).await;
    let described = wyrd_client::bifrost::TableConfig::describe_with(writer.client(), SPANS)
        .await
        .expect("the canonical span ledger describes itself");
    let scope = unique_table("scribe_canonical");
    writer
        .write_batch(
            SPANS,
            &fixture::spans(described.user_schema(), &scope, ANCHOR),
        )
        .await
        .expect("the canonical span batch is accepted");
    server
        .flush_bifrost()
        .await
        .expect("this pod publishes what it accepted");

    let flat = query_rows(
        &writer,
        &format!(
            "SELECT name, CAST(gen_ai_usage_input_tokens AS BIGINT) AS input_tokens, \
             CAST(status_code AS BIGINT) AS status_code FROM {SPANS} \
             WHERE scope_name = '{scope}' AND deployment_environment = '{environment}' \
             AND gen_ai_request_model = '{model}' AND resource_present AND scope_present \
             ORDER BY start_time_unix_nano",
            environment = fixture::SPAN_ENVIRONMENT,
            model = fixture::MODEL
        ),
    )
    .await;
    assert_eq!(
        text_values(&flat, "name"),
        vec![
            "chat claude-opus-5".to_owned(),
            "execute_tool search".to_owned()
        ],
        "the parent GenAI span and the tool span it made both read back"
    );
    assert_eq!(
        int_values(&flat, "input_tokens"),
        vec![fixture::INPUT_TOKENS, 64],
        "the promoted GenAI token columns read back exactly"
    );
    assert_eq!(
        int_values(&flat, "status_code"),
        vec![1, 2],
        "the child span keeps the error status it was written with"
    );

    let nested = query_rows(
        &writer,
        &format!(
            "SELECT CAST(array_length(events) AS BIGINT) AS events, \
             CAST(array_length(links) AS BIGINT) AS links FROM {SPANS} \
             WHERE scope_name = '{scope}' AND parent_span_id IS NULL"
        ),
    )
    .await;
    assert_eq!(
        (int_values(&nested, "events"), int_values(&nested, "links")),
        (vec![1], vec![1]),
        "the parent span keeps the one event and one link it was written with"
    );

    let other = server
        .seed_tenant(&unique_table("canonical_isolation"))
        .await
        .expect("a second active tenant is seeded");
    server
        .ensure_builtin_table_for_test(other, "traces", "spans")
        .await
        .expect("the canonical span ledger is provisioned for the second tenant");
    let stranger = tenant_writer(server, other).await;
    assert!(
        query_rows(
            &stranger,
            &format!("SELECT name FROM {SPANS} WHERE scope_name = '{scope}'"),
        )
        .await
        .is_empty(),
        "a second tenant reading the same canonical ledger sees no row of the first"
    );
}

/// Drain one public read into its batches.
///
/// # Panics
///
/// Panics when the query cannot start or does not reach a successful terminal.
async fn query_rows(
    writer: &wyrd_testing::bifrost::write::BifrostWriter,
    sql: &str,
) -> Vec<RecordBatch> {
    let mut stream = wyrd_client::Bifrost::query_only(writer.client())
        .query(&BifrostQueryRequest {
            params: Vec::new(),
            sql: sql.to_owned(),
            deadline_ms: Some(60_000),
            profile: false,
            row_limit: None,
        })
        .await
        .expect("the public query starts");
    let mut batches = Vec::new();
    while let Some(batch) = stream
        .next_batch()
        .await
        .expect("the public query reaches its successful terminal")
    {
        batches.push(batch);
    }
    batches
}

/// Collect one `Utf8` column's values across every batch, in order.
///
/// # Panics
///
/// Panics when the column is absent or is not `Utf8`.
fn text_values(batches: &[RecordBatch], name: &str) -> Vec<String> {
    let mut values = Vec::new();
    for batch in batches {
        let array = batch
            .column_by_name(name)
            .unwrap_or_else(|| panic!("column `{name}`"))
            .as_any()
            .downcast_ref::<arrow::array::StringArray>()
            .unwrap_or_else(|| panic!("column `{name}` is not Utf8"));
        values.extend((0..array.len()).map(|index| array.value(index).to_owned()));
    }
    values
}

/// Collect one `Int64` column's values across every batch, in order.
///
/// # Panics
///
/// Panics when the column is absent, is not `Int64`, or carries a null.
fn int_values(batches: &[RecordBatch], name: &str) -> Vec<i64> {
    let mut values = Vec::new();
    for batch in batches {
        let array = batch
            .column_by_name(name)
            .unwrap_or_else(|| panic!("column `{name}`"))
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap_or_else(|| panic!("column `{name}` is not Int64"));
        for index in 0..array.len() {
            assert!(array.is_valid(index), "column `{name}` carries no null");
            values.push(array.value(index));
        }
    }
    values
}

/// Requires two runs of the same bytes to have produced the same public result.
///
/// The comparison is deliberately over identity-free shape. Two runs happen on
/// two fresh clusters, so their tenant UUIDs, SQL row UUIDs, object keys, file
/// checksums, and encoded byte sizes are necessarily different and comparing
/// them would only assert that two temporary directories differ. What must not
/// differ is everything a caller can observe: the boundaries reached and their
/// order, the rows acknowledged at each, the digest of the rows read back, how
/// many objects each tenant published and the row and row-group shape of each,
/// the recovery a restart produced, and the drain each pod completed. The
/// intentional `cache_mode` field and the cache counters are the only other
/// exclusions, because those are precisely what the two compositions differ in.
///
/// # Panics
/// Panics on the first observable difference between the two runs.
fn assert_parity(uncached: &ScribeProductionEvidenceV1, cached: &ScribeProductionEvidenceV1) {
    assert_eq!(
        uncached.version, cached.version,
        "both runs execute the same contract version"
    );
    let names = |evidence: &ScribeProductionEvidenceV1| {
        evidence
            .checkpoints
            .iter()
            .map(|checkpoint| checkpoint.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(uncached),
        names(cached),
        "both runs must reach the same boundaries in the same order"
    );
    for (left, right) in uncached.checkpoints.iter().zip(&cached.checkpoints) {
        assert_eq!(
            left.acknowledged_rows, right.acknowledged_rows,
            "boundary {:?} acknowledged different row counts",
            left.name
        );
        assert_eq!(
            left.observed_row_digest, right.observed_row_digest,
            "boundary {:?} read back different rows",
            left.name
        );
        assert_eq!(
            left.recovered, right.recovered,
            "boundary {:?} produced different recovery evidence",
            left.name
        );
        assert_eq!(
            publication_shape(left.published.values()),
            publication_shape(right.published.values()),
            "boundary {:?} published a different set of objects",
            left.name
        );
        match (left.drained.as_ref(), right.drained.as_ref()) {
            (None, None) => {}
            (Some(left_drain), Some(right_drain)) => {
                assert_eq!(
                    (
                        left_drain.servers_stopped,
                        left_drain.listeners_stopped,
                        left_drain.admitted,
                        left_drain.queued,
                        left_drain.wal_streams,
                        left_drain.supervised_tasks,
                    ),
                    (
                        right_drain.servers_stopped,
                        right_drain.listeners_stopped,
                        right_drain.admitted,
                        right_drain.queued,
                        right_drain.wal_streams,
                        right_drain.supervised_tasks,
                    ),
                    "boundary {:?} drained differently",
                    left.name
                );
            }
            _ => panic!(
                "boundary {:?} carries drain evidence in only one run",
                left.name
            ),
        }
    }
}

/// Projects one boundary's publication into its identity-free shape.
///
/// Tenant slugs, object keys, checksums, and byte sizes are all fixture- or
/// content-derived and cannot match across fresh clusters. What survives is the
/// number of objects each tenant published and, per object, the logical table
/// it belongs to, its Iceberg spec identities, its row count, its row-group
/// count, and its per-field value and null counts — the shape a reader sees.
fn publication_shape<'a>(
    published: impl Iterator<Item = &'a Vec<ScribePublishedHotFileV1>>,
) -> (Vec<usize>, Vec<PublishedFileShape>) {
    let mut counts = Vec::new();
    let mut shapes = Vec::new();
    for files in published {
        counts.push(files.len());
        for file in files {
            shapes.push(PublishedFileShape {
                namespace: file.namespace.clone(),
                table_name: file.table_name.clone(),
                partition_spec_id: file.partition.spec_id,
                sort_order_id: file.sort_order_id,
                record_count: file.data_file.record_count,
                row_groups: file.data_file.split_offsets.as_ref().map_or(0, Vec::len),
                value_counts: file.data_file.value_counts.clone(),
                null_value_counts: file.data_file.null_value_counts.clone(),
            });
        }
    }
    counts.sort_unstable();
    shapes.sort();
    (counts, shapes)
}

/// One published object's identity-free, cluster-independent shape.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PublishedFileShape {
    /// Logical namespace the object belongs to.
    namespace: String,
    /// Logical table the object belongs to.
    table_name: String,
    /// Iceberg partition-spec identity the object was written under.
    partition_spec_id: i32,
    /// Iceberg sort-order identity the object was written under.
    sort_order_id: i32,
    /// Rows the object contains.
    record_count: u64,
    /// Row groups the object was sealed with.
    row_groups: usize,
    /// Values, including nulls, per Iceberg field id.
    value_counts: std::collections::BTreeMap<i32, u64>,
    /// Null values per Iceberg field id.
    null_value_counts: std::collections::BTreeMap<i32, u64>,
}

/// Asserts an unwritten table's strict read reaches a clean empty terminal.
async fn assert_empty_table_reads_cleanly(server: &wyrd_testing::WyrdTestServer) {
    let tenant = server.data_tenant_id();
    let table = register_table(
        server,
        tenant,
        BifrostNamespace::Datasets,
        &unique_table("empty_query"),
    )
    .await;
    let reader = tenant_writer(server, tenant).await;
    let mut empty = wyrd_client::Bifrost::query_only(reader.client())
        .query(&BifrostQueryRequest {
            params: Vec::new(),
            sql: format!("SELECT value FROM {table}"),
            deadline_ms: Some(60_000),
            profile: false,
            row_limit: None,
        })
        .await
        .expect("empty public query starts");
    assert!(
        empty
            .next_batch()
            .await
            .expect("empty public query reaches its successful terminal")
            .is_none(),
        "empty logical results must not emit zero-row batch frames"
    );
}

/// An undialable ready Scribe peer degrades a public read to known live loss.
///
/// This drives the public SDK against an active, unflushed generation on pod
/// 0's Scribe and reads it through pod 1, so pod 1's Oracle must reach that
/// remote Scribe over the private peer RPC. The test then replaces only pod
/// 0's durable Scribe membership address with a concrete closed loopback
/// endpoint and refreshes the production registry snapshots. The known Scribe
/// is unreachable before
/// any row, so the query ends `Degraded` with `LiveTailUnavailable` and returns
/// none of the unreachable live rows; it is never reported as complete. The
/// production metric window records that terminal as one Degraded Gate
/// stream and one Degraded Oracle execution, with no Success sample.
///
/// # Panics
///
/// Panics when setup fails, the HTTPS endpoint is invalid or unreachable,
/// fault injection changes its host/scheme, or the public query fails, emits a
/// live row, or ends without the degraded terminal.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn scribe_undialable_private_peer_degrades_live_coverage() {
    // Two pods, because a node always captures and reads its own Scribe in
    // process, with or without peer TLS; only a remote Scribe is reached
    // through its advertised private address, so only a remote one can be
    // made undialable.
    let (_telemetry_guard, telemetry) =
        shared_process_telemetry_for_test().expect("process production telemetry");
    let cluster = WyrdTestCluster::start_spec(BifrostClusterSpec::two_mixed())
        .await
        .expect("the two-pod peer cluster starts");
    let owner = cluster.server(0).expect("pod 0");
    let reader = cluster.server(1).expect("pod 1");
    let tenant = owner.data_tenant_id();
    let table = register_table(
        owner,
        tenant,
        BifrostNamespace::Datasets,
        &unique_table("undialable_peer"),
    )
    .await;
    let writer = tenant_writer(owner, tenant).await;
    append_active_row(&writer, &table).await;
    let reader_client = tenant_writer(reader, tenant).await;

    cluster
        .refresh_oracle_snapshots()
        .await
        .expect("membership snapshots refresh");
    let owner_node = owner.node_id().as_uuid();
    let snapshot = reader
        .state()
        .oracle_cluster()
        .expect("mixed pod 1 owns the Oracle cluster registry")
        .snapshot();
    let scribe = snapshot
        .live_scribes()
        .into_iter()
        .find(|scribe| scribe.key.node_id.as_uuid() == owner_node)
        .expect("pod 1 sees pod 0's ready Scribe membership");
    assert!(!scribe.address.ends_with(":0"));
    let mut endpoint = Url::parse(&scribe.address).expect("private peer advertises a URL");
    assert_eq!(endpoint.scheme(), "https");
    let host = endpoint
        .host_str()
        .expect("private peer URL has a host")
        .to_owned();
    let port = endpoint
        .port()
        .expect("private peer URL has an explicit port");
    tokio::net::TcpStream::connect((host.as_str(), port))
        .await
        .expect("advertised private Scribe endpoint is reachable before readiness");

    let closed = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .expect("reserve closed endpoint")
        .local_addr()
        .expect("closed endpoint address");
    endpoint
        .set_port(Some(closed.port()))
        .expect("private peer URL accepts a port");
    assert_eq!(endpoint.scheme(), "https");
    assert_eq!(endpoint.host_str(), Some(host.as_str()));
    assert!(
        tokio::net::TcpStream::connect((host.as_str(), closed.port()))
            .await
            .is_err()
    );
    let pool = cluster
        .pg_fixture()
        .superuser_pool()
        .expect("system membership pool");
    sqlx::query(
        "UPDATE vala.cluster_nodes SET advertise_addr=$1, heartbeat_at=now(), ready=true \
         WHERE data_tenant_id=$2 AND node_id=$3 AND role='scribe'",
    )
    .bind(endpoint.as_str())
    .bind(uuid::Uuid::from(wyrd_spec::DataTenantId::SYSTEM_OWNER))
    .bind(owner_node)
    .execute(&pool)
    .await
    .expect("inject undialable private membership");
    cluster
        .refresh_oracle_snapshots()
        .await
        .expect("Oracle observes the undialable membership");

    let window = telemetry.checkpoint().expect("query telemetry window");
    let mut stream = wyrd_client::Bifrost::query_only(reader_client.client())
        .query(&BifrostQueryRequest {
            params: Vec::new(),
            sql: format!("SELECT value FROM {table}"),
            deadline_ms: Some(5_000),
            profile: false,
            row_limit: None,
        })
        .await
        .expect("a known live loss does not refuse the query");
    while let Some(batch) = stream
        .next_batch()
        .await
        .expect("a known live loss reaches a degraded terminal")
    {
        assert_eq!(
            batch.num_rows(),
            0,
            "an unreachable Scribe emitted a live row"
        );
    }
    let terminal = stream.terminal().expect("degraded terminal");
    assert_eq!(
        terminal.outcome,
        wyrd_spec::vala::api::QueryTerminalOutcome::Degraded
    );
    assert_eq!(
        terminal.warnings,
        vec![wyrd_spec::vala::api::QueryWarning::LiveTailUnavailable]
    );
    // Both owners record their terminal before the terminal frame is yielded,
    // so the window already holds them: the Degraded result is its own
    // outcome on the Gate stream and on the Oracle execution, never Success.
    let delta = telemetry
        .delta_since(&window)
        .expect("query telemetry delta");
    let outcomes = |family: &str, kind: BifrostMetricKind| -> Vec<(String, f64)> {
        delta
            .metrics
            .iter()
            .filter(|sample| sample.family == family && sample.kind == kind && sample.value != 0.0)
            .map(|sample| {
                (
                    sample.labels.get("outcome").cloned().unwrap_or_default(),
                    sample.value,
                )
            })
            .collect()
    };
    assert_eq!(
        outcomes(
            "bifrost_gate_query_streams_total",
            BifrostMetricKind::Counter
        ),
        vec![("degraded".to_owned(), 1.0)],
        "the Gate stream terminal is exactly one Degraded outcome"
    );
    assert_eq!(
        outcomes(
            "oracle_query_duration_seconds",
            BifrostMetricKind::HistogramCount
        ),
        vec![("degraded".to_owned(), 1.0)],
        "the Oracle execution is exactly one Degraded observation"
    );

    cluster
        .shutdown()
        .await
        .expect("the cluster drains cleanly");
}

/// Builds one public SDK client scoped to the supplied workload tenant.
async fn tenant_writer(
    server: &wyrd_testing::WyrdTestServer,
    tenant: wyrd_spec::DataTenantId,
) -> wyrd_testing::bifrost::write::BifrostWriter {
    let bootstrap = server
        .bootstrap_service_in_tenant(tenant, &unique_table("peer_client"), &["admin"])
        .await
        .expect("tenant service bootstrap");
    let api_key = bootstrap.api_key().expect("service API key").clone();
    let card_ref = bootstrap
        .card_ref()
        .expect("service bootstrap has a Card scope")
        .clone();
    wyrd_testing::bifrost::write::BifrostWriter::connect(
        ClientConfig {
            grpc: GrpcConfig {
                endpoint: server.grpc_url().expect("bound gRPC URL"),
                connect_retries: 0,
                ..GrpcConfig::default()
            },
            http: HttpConfig {
                base_url: server.base_url().expect("bound HTTP URL").to_owned(),
                ..HttpConfig::default()
            },
            credential: Some(api_key),
            ..ClientConfig::default()
        },
        card_ref,
    )
    .await
    .expect("tenant SDK write door")
}

/// Appends one row without flushing so the read needs the live Scribe tier.
async fn append_active_row(writer: &wyrd_testing::bifrost::write::BifrostWriter, table: &str) {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        false,
    )]));
    writer
        .write(table, &schema, [br#"{"value": 7}"#.to_vec()])
        .await
        .expect("active row append");
}

/// Optional and scoped Card correlation, end to end through the public routes.
///
/// A real writer supplies `card_ref` per row: some rows carry none, some carry
/// the principal's own root Card, and some carry a component Card the mint
/// signed into the same scope. The server stamps only the UID the mint signed
/// onto that exact identity, and it does so with no ingest Card resolver of any
/// kind — the pod runs the default production composition, so a stamped UID
/// that matches the registry row can only have come from the signed claim.
///
/// # Panics
///
/// Panics when an uncorrelated row is stamped, when a correlated row does not
/// carry its own registry UID, when the publisher is not the writing principal,
/// or when an out-of-scope Card is admitted.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn scribe_optional_and_scoped_card_correlation_journey() {
    let server = start_scribe_server().await;
    let tenant = server.data_tenant_id();
    let table = register_table(
        &server,
        tenant,
        BifrostNamespace::Datasets,
        &unique_table("card_correlation"),
    )
    .await;

    let bootstrap = server
        .bootstrap_service_in_tenant(tenant, &unique_table("card_writer"), &["admin"])
        .await
        .expect("the writing service bootstraps");
    let root = bootstrap
        .card_ref()
        .expect("a service principal is bound to a root Card")
        .clone();
    let principal_id = bootstrap.id();
    let api_key = bootstrap.api_key().expect("service API key").clone();
    let secondary = declare_component_card(&server, &root).await;

    let client = wyrd_client::WyrdClient::with_config(ClientConfig {
        grpc: GrpcConfig {
            endpoint: server.grpc_url().expect("bound gRPC URL"),
            connect_retries: 0,
            ..GrpcConfig::default()
        },
        http: HttpConfig {
            base_url: server.base_url().expect("bound HTTP URL").to_owned(),
            ..HttpConfig::default()
        },
        credential: Some(api_key),
        ..ClientConfig::default()
    })
    .expect("the writer's SDK client");

    let root_uid = registry_card_uid(&server, &root).await;
    let secondary_uid = registry_card_uid(&server, &secondary).await;
    append_correlated(
        &client,
        &table,
        &[
            (1, None),
            (2, Some(root_uid.clone())),
            (3, Some(secondary_uid.clone())),
        ],
    )
    .await
    .expect("optional and scoped correlations are admitted");

    let stamped = read_correlation(&client, &table).await;
    assert_eq!(
        stamped,
        vec![
            (1, None, principal_id.to_string()),
            (2, Some(root_uid), principal_id.to_string()),
            (3, Some(secondary_uid), principal_id.to_string()),
        ],
        "each row keeps its own signed Card UID and the exact publishing principal"
    );

    let refusal = append_correlated(
        &client,
        &table,
        &[(4, Some(uuid::Uuid::now_v7().to_string()))],
    )
    .await
    .expect_err("an out-of-scope Card is refused");
    let refused_code = match &refusal {
        wyrd_spec::error::WyrdError::UpstreamFailure { details, .. } => details
            .get("original_code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        other => other.code().to_owned(),
    };
    assert_eq!(
        refused_code, "WYRD_VALA_403_BIFROST_CARD_SCOPE",
        "the refusal is the typed scope denial, got {refusal:?}"
    );
    assert_eq!(
        read_correlation(&client, &table)
            .await
            .iter()
            .map(|(value, _, _)| *value)
            .collect::<Vec<_>>(),
        vec![1, 2, 3],
        "the refused batch left no row behind"
    );

    server.shutdown().await.expect("the server drains cleanly");
}

/// An unbound writer attributes rows to any registered observation-target
/// Card in its tenant, end to end through the public routes.
///
/// The tenant administrator binds no Card, so its signed claims name no Card
/// scope at all. A row naming a registered Service still stamps that Card's
/// registry UID, while a row naming an unregistered Card, or a registered Card
/// of a kind observations are never attributed to, refuses its frame with the
/// same typed scope denial a Card-bound writer receives.
///
/// # Panics
///
/// Panics when the registered Card is not stamped with its registry UID, when
/// an unregistered or non-observation Card is admitted, or when a refusal
/// leaves a row behind.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn scribe_unbound_writer_card_attribution_journey() {
    let server = start_scribe_server().await;
    let tenant = server.data_tenant_id();
    let table = register_table(
        &server,
        tenant,
        BifrostNamespace::Datasets,
        &unique_table("unbound_attribution"),
    )
    .await;
    let observed = server
        .bootstrap_service_in_tenant(tenant, &unique_table("observed"), &["viewer"])
        .await
        .expect("the observed Service registers")
        .card_ref()
        .expect("a bootstrapped service is bound to its Card")
        .clone();
    let client = wyrd_client::WyrdClient::with_config(ClientConfig {
        grpc: GrpcConfig {
            endpoint: server.grpc_url().expect("bound gRPC URL"),
            connect_retries: 0,
            ..GrpcConfig::default()
        },
        http: HttpConfig {
            base_url: server.base_url().expect("bound HTTP URL").to_owned(),
            ..HttpConfig::default()
        },
        credential: Some(server.tenant_admin_key().await.expect("tenant admin key")),
        ..ClientConfig::default()
    })
    .expect("the administrator's SDK client");
    let verifier = wyrd_client::cards::Cards::connect_with(&client)
        .await
        .expect("handle connects")
        .declare_from_path(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/cards/scheduled_drift_alerts_operator/latency-error-budget.yaml"
        ))
        .await
        .expect("the Verifier registers");
    let observed_uid = registry_card_uid(&server, &observed).await;
    append_correlated(
        &client,
        &table,
        &[(1, None), (2, Some(observed_uid.clone()))],
    )
    .await
    .expect("a registered observation target is attributable");
    let stamped = read_correlation(&client, &table)
        .await
        .into_iter()
        .map(|(value, subject_card_uid, _principal)| (value, subject_card_uid))
        .collect::<Vec<_>>();
    assert_eq!(
        stamped,
        vec![(1, None), (2, Some(observed_uid))],
        "the registered Card is stamped with its registry UID"
    );

    for refused in [
        uuid::Uuid::now_v7().to_string(),
        registry_card_uid(&server, &verifier.root).await,
    ] {
        let refusal = append_correlated(&client, &table, &[(3, Some(refused.clone()))])
            .await
            .expect_err("only registered observation targets are attributable");
        let code = match &refusal {
            wyrd_spec::error::WyrdError::UpstreamFailure { details, .. } => details
                .get("original_code")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            other => other.code().to_owned(),
        };
        assert_eq!(
            code, "WYRD_VALA_403_BIFROST_CARD_SCOPE",
            "{refused}: {refusal:?}"
        );
    }
    assert_eq!(
        read_correlation(&client, &table).await.len(),
        2,
        "the refused batches left no row behind"
    );

    server.shutdown().await.expect("the server drains cleanly");
}

/// Declare one component Card on the writer's root Service Card.
///
/// The mint walk signs every observation-target component of the root spec into
/// the token's Card scope, so this is what gives the journey a second, non-root
/// scope member to correlate against. Returns the component's `CardRef`.
///
/// # Panics
///
/// Panics when the component Card cannot be registered or the root spec cannot
/// be rewritten to declare it.
async fn declare_component_card(
    server: &wyrd_testing::WyrdTestServer,
    root: &wyrd_spec::reference::CardRef,
) -> wyrd_spec::reference::CardRef {
    use wyrd_spec::envelope::{CardKind, Spec};

    let component = wyrd_spec::reference::CardRef {
        uid: Some(
            wyrd_spec::ids::CardUid::new(uuid::Uuid::now_v7().to_string()).expect("component uid"),
        ),
        name: wyrd_spec::ids::CardName::new(unique_table("component")).expect("component name"),
        ..root.clone()
    };
    let component_spec = Spec::from_kind_and_value(&CardKind::Service, serde_json::json!({}))
        .expect("the component Service spec is valid");
    let root_spec = Spec::from_kind_and_value(
        &CardKind::Service,
        serde_json::json!({
            "components": [{
                "alias": "component",
                "ref": wyrd_spec::reference::CardRef { uid: None, ..component.clone() },
            }],
        }),
    )
    .expect("the root Service spec declares its component");

    let pool = server.pg_fixture().superuser_pool().expect("registry pool");
    let (component_hash, _) = component_spec
        .canonical_hash_with_bytes()
        .expect("component spec hashes");
    sqlx::query(
        "INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, \
         spec_hash, artifact_hash, labels, annotations, status, sub_principal_id, act_principal_id) \
         SELECT $1, root.data_tenant_id, $2, $3, $4, $5, $6, NULL, '{}'::jsonb, '{}'::jsonb, \
         'active', root.sub_principal_id, root.act_principal_id FROM wyrd.cards root WHERE root.card_uid = $7",
    )
    .bind(
        component
            .uid
            .as_ref()
            .expect("component uid is set")
            .as_uuid(),
    )
    .bind(CardKind::Service.wire_name())
    .bind(component.name.as_str())
    .bind(component.version.as_str())
    .bind(serde_json::to_value(&component_spec).expect("component spec encodes"))
    .bind(component_hash.as_str())
    .bind(root.uid.as_ref().expect("root uid is set").as_uuid())
    .execute(&pool)
    .await
    .expect("the component Card registers");

    let (root_hash, _) = root_spec
        .canonical_hash_with_bytes()
        .expect("root spec hashes");
    // A Card's spec is immutable, so the root is re-registered under the same
    // identity carrying the component declaration the mint walk must follow.
    sqlx::query("DELETE FROM wyrd.cards WHERE card_uid = $1")
        .bind(root.uid.as_ref().expect("root uid is set").as_uuid())
        .execute(&pool)
        .await
        .expect("the authored root Card is retired");
    sqlx::query(
        "INSERT INTO wyrd.cards (card_uid, data_tenant_id, kind, name, version, spec, \
         spec_hash, artifact_hash, labels, annotations, status, sub_principal_id, act_principal_id) \
         SELECT $1, component.data_tenant_id, $2, $3, $4, $5, $6, NULL, '{}'::jsonb, \
         '{}'::jsonb, 'active', component.sub_principal_id, \
         component.act_principal_id FROM wyrd.cards component \
         WHERE component.card_uid = $7",
    )
    .bind(root.uid.as_ref().expect("root uid is set").as_uuid())
    .bind(CardKind::Service.wire_name())
    .bind(root.name.as_str())
    .bind(root.version.as_str())
    .bind(serde_json::to_value(&root_spec).expect("root spec encodes"))
    .bind(root_hash.as_str())
    .bind(
        component
            .uid
            .as_ref()
            .expect("component uid is set")
            .as_uuid(),
    )
    .execute(&pool)
    .await
    .expect("the root Card declares its component");

    component
}

/// Read one Card's registry UID exactly as the mint walk resolved it.
///
/// # Panics
///
/// Panics when the Card is absent from the tenant registry.
async fn registry_card_uid(
    server: &wyrd_testing::WyrdTestServer,
    card: &wyrd_spec::reference::CardRef,
) -> String {
    let pool = server.pg_fixture().superuser_pool().expect("registry pool");
    let uid: uuid::Uuid = sqlx::query_scalar(
        "SELECT card_uid FROM wyrd.cards WHERE kind = $1 AND name = $2 AND version = $3",
    )
    .bind(card.kind.wire_name())
    .bind(card.name.as_str())
    .bind(card.version.as_str())
    .fetch_one(&pool)
    .await
    .expect("the Card is registered");
    uid.to_string()
}

/// Append one batch whose rows carry the caller's own optional `card_ref`.
///
/// # Errors
///
/// Returns the stable Wyrd error the public ingest route produced.
///
/// # Panics
///
/// Panics when the batch cannot be built or IPC-encoded, or the public ingest
/// transport cannot connect.
async fn append_correlated(
    client: &wyrd_client::WyrdClient,
    table: &str,
    rows: &[(i64, Option<String>)],
) -> Result<(), wyrd_spec::error::WyrdError> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("value", DataType::Int64, false),
        Field::new(
            wyrd_spec::vala::managed_columns::SUBJECT_CARD_UID,
            DataType::Utf8,
            true,
        ),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(
                rows.iter().map(|(value, _)| *value).collect::<Vec<_>>(),
            )),
            Arc::new(arrow::array::StringArray::from(
                rows.iter()
                    .map(|(_, card)| card.clone())
                    .collect::<Vec<_>>(),
            )),
        ],
    )
    .expect("correlated batch");
    let mut ipc = Vec::new();
    let mut writer =
        arrow::ipc::writer::StreamWriter::try_new(&mut ipc, schema.as_ref()).expect("IPC writer");
    writer.write(&batch).expect("IPC batch");
    writer.finish().expect("IPC terminal");
    wyrd_testing::bifrost::write::RawIngest::connect(client)
        .await
        .expect("public ingest transport")
        .insert(table, uuid::Uuid::now_v7(), ipc)
        .await
        .map(|_request_id| ())
}

/// Read every row's value, stamped Card UID, and publishing principal.
///
/// # Panics
///
/// Panics when the public read fails or a managed column is missing or
/// carries the wrong Arrow type.
async fn read_correlation(
    client: &wyrd_client::WyrdClient,
    table: &str,
) -> Vec<(i64, Option<String>, String)> {
    let sql =
        format!("SELECT value, subject_card_uid, sub_principal_id FROM {table} ORDER BY value");
    let mut stream = wyrd_client::Bifrost::query_only(client)
        .query(&BifrostQueryRequest {
            params: Vec::new(),
            sql: sql.clone(),
            deadline_ms: Some(120_000),
            profile: false,
            row_limit: None,
        })
        .await
        .unwrap_or_else(|error| panic!("public query `{sql}` starts: {error}"));
    let mut rows = Vec::new();
    while let Some(batch) = stream
        .next_batch()
        .await
        .unwrap_or_else(|error| panic!("public query `{sql}` streams: {error}"))
    {
        let values = batch
            .column_by_name("value")
            .and_then(|column| column.as_any().downcast_ref::<Int64Array>())
            .expect("value is Int64");
        let uids = batch
            .column_by_name("subject_card_uid")
            .and_then(|column| column.as_any().downcast_ref::<arrow::array::StringArray>())
            .expect("subject_card_uid is Utf8");
        let principals = batch
            .column_by_name("sub_principal_id")
            .and_then(|column| column.as_any().downcast_ref::<arrow::array::StringArray>())
            .expect("sub_principal_id is Utf8");
        for row in 0..batch.num_rows() {
            rows.push((
                values.value(row),
                (!uids.is_null(row)).then(|| uids.value(row).to_owned()),
                principals.value(row).to_owned(),
            ));
        }
    }
    rows.sort_by_key(|(value, _, _)| *value);
    rows
}

/// Rows in a near-maximum legal request.
///
/// Scribe materializes about 200 bytes per `value` row once the managed columns
/// are added, and refuses a request whose material exceeds the 64-MiB default
/// ceiling; 300,000 rows stays just inside it.
const MAX_REQUEST_ROWS: i64 = 300_000;

/// An acknowledged near-maximum request stays readable through stage pressure,
/// publishes once on retry, retires its WAL, and survives restart.
///
/// The acknowledgement is the durable promise: WAL sync and memtable insertion
/// happen before it, and nothing that follows may retract it. The case fills
/// the pod's one shared root after the acknowledgement so the stage attempt
/// cannot charge its sorted candidate. That attempt must settle promptly as a
/// retained generation and leave the rows where they were — live, unpublished,
/// and WAL-backed — rather than park on a predicted workspace. Once the root
/// has room, the retried stage publishes the rows exactly once and retires the
/// WAL segments that backed the acknowledgement. The pod is then restarted on
/// the same data root, and a resend of the acknowledged batch must neither
/// duplicate the rows nor publish them again.
///
/// # Panics
///
/// Panics when the near-maximum request is refused, when a stage under a full
/// root publishes or loses rows, when the retry does not publish every row
/// once, when the acknowledged WAL is not retired, or when restart or a resent
/// batch changes the rows.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn acknowledged_rows_survive_stage_pressure_and_restart() {
    let data_root = tempfile::tempdir().expect("durable Bifrost data root");
    let builder = || {
        wyrd_testing::WyrdTestServer::builder()
            .with_durable_bifrost_data_root(data_root.path().to_path_buf())
    };
    let server = builder()
        .start_bound()
        .await
        .expect("the pod starts on a durable data root");
    let tenant = server.data_tenant_id();
    let name = unique_table("stage_pressure_restart");
    let table = register_table(&server, tenant, BifrostNamespace::Datasets, &name).await;
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);

    let batch_id = uuid::Uuid::now_v7();
    let rows: Vec<i64> = (0..MAX_REQUEST_ROWS).collect();
    append_values(&client, &table, batch_id, &rows)
        .await
        .expect("the near-maximum legal request is acknowledged");
    assert_eq!(sorted_values(&client, &table).await, rows);
    server
        .settle_bifrost_outbox()
        .await
        .expect("the read's audit row reaches Scribe before the root fills");
    let wal_root = server
        .scribe_wal_root_for_test()
        .expect("the pod composes a WAL")
        .to_path_buf();
    // WAL payloads are compressed, so their size proves nothing about the
    // rows; the restart below proves the whole request was durable.
    let acknowledged_segments = wal_segments(&wal_root);
    assert!(
        !acknowledged_segments.is_empty(),
        "the acknowledgement is WAL-backed"
    );

    let occupant = server
        .state()
        .bifrost_resources()
        .and_then(bifrost_oracle::resources::BifrostRoleResources::forge)
        .expect("the embedded pod hosts Forge")
        .occupy_root_for_test();
    tokio::time::timeout(std::time::Duration::from_mins(1), server.flush_bifrost())
        .await
        .expect("a stage under a full root settles promptly instead of waiting for bytes")
        .expect("a refused stage attempt retains its generation rather than failing the pod");
    assert_eq!(
        published_rows(&server, tenant, &name).await,
        0,
        "a failed stage attempt may not publish"
    );
    drop(occupant);
    assert_eq!(
        sorted_values(&client, &table).await,
        rows,
        "the live authority keeps every acknowledged row after a failed stage"
    );

    server
        .flush_bifrost()
        .await
        .expect("the retried stage publishes the retained rows");
    assert_eq!(
        published_rows(&server, tenant, &name).await,
        MAX_REQUEST_ROWS as u64,
        "publication accounts for every acknowledged row exactly once"
    );
    assert_eq!(sorted_values(&client, &table).await, rows);
    let retained: Vec<_> = acknowledged_segments
        .iter()
        .filter(|(path, _)| path.exists())
        .collect();
    assert!(
        retained.is_empty(),
        "published rows retire the WAL segments that backed them: {retained:?}"
    );

    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("the pod restarts on its retained data root");
    let client = endpoint_client(&server, &key);
    assert_eq!(
        sorted_values(&client, &table).await,
        rows,
        "restart serves exactly the acknowledged rows"
    );
    append_values(&client, &table, batch_id, &rows)
        .await
        .expect("a resent acknowledged batch is acknowledged");
    assert_eq!(
        sorted_values(&client, &table).await,
        rows,
        "a resent acknowledged batch may not duplicate its rows"
    );
    server
        .flush_bifrost()
        .await
        .expect("the restarted pod drains its staged work");
    assert_eq!(
        published_rows(&server, tenant, &name).await,
        MAX_REQUEST_ROWS as u64,
        "a resent acknowledged batch is not published a second time"
    );

    server.shutdown().await.expect("the server drains cleanly");
}

/// Lists every WAL segment file under `root` with its size in bytes.
///
/// # Panics
///
/// Panics when the WAL tree cannot be walked.
fn wal_segments(root: &std::path::Path) -> Vec<(std::path::PathBuf, u64)> {
    let mut segments = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).expect("the WAL tree is readable") {
            let entry = entry.expect("a WAL entry is readable");
            let metadata = entry.metadata().expect("WAL entry metadata");
            if metadata.is_dir() {
                pending.push(entry.path());
            } else if entry.path().extension().is_some_and(|ext| ext == "wal") {
                segments.push((entry.path(), metadata.len()));
            }
        }
    }
    segments
}

/// Requires every composite row once, and exact results for filters on each
/// partition dimension.
///
/// # Panics
///
/// Panics when any read differs.
async fn assert_composite_reads(client: &wyrd_client::WyrdClient, table: &str, stage: &str) {
    let all: Vec<i64> = (0..COMPOSITE_ROWS).collect();
    let pick = |keep: fn(i64) -> bool| {
        all.iter()
            .copied()
            .filter(|row| keep(*row))
            .collect::<Vec<_>>()
    };
    for (filter, expected) in [
        ("TRUE", all.clone()),
        ("customer IS NULL", pick(|row| row % 3 == 2)),
        ("customer = 'a'", pick(|row| row % 3 == 0)),
        ("shard = 3", pick(|row| row % 5 == 3)),
        (
            &*format!(
                "event_time >= to_timestamp_micros({})",
                composite_first_hour_micros() + COMPOSITE_HOUR_MICROS
            ),
            pick(|row| row % 2 == 1),
        ),
    ] {
        assert_eq!(
            super::support::read_sql(
                client,
                &format!("SELECT value FROM {table} WHERE {filter} ORDER BY value")
            )
            .await,
            expected,
            "{stage}: `{filter}` returns each matching row once"
        );
    }
}

/// Composite and null partitions read back exactly once while active, staged,
/// and published, across restarts on a retained root, through a resent batch,
/// and from a peer pod.
///
/// # Panics
///
/// Panics when any stage reads a missing, duplicated, or misfiled row.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn composite_partitions_survive_lifecycle_and_peers() {
    let data_root = tempfile::tempdir().expect("durable Bifrost data root");
    let builder = || {
        wyrd_testing::WyrdTestServer::builder()
            .with_durable_bifrost_data_root(data_root.path().to_path_buf())
    };
    let server = builder().start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let name = unique_table("composite_lifecycle");
    let table = register_composite_table(&server, tenant, &name).await;
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    let batch_id = uuid::Uuid::now_v7();
    super::support::append_batch(&client, &table, batch_id, &composite_batch())
        .await
        .expect("the composite batch is acknowledged");
    assert_composite_reads(&client, &table, "active").await;

    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("restarts");
    let client = endpoint_client(&server, &key);
    assert_composite_reads(&client, &table, "replayed").await;

    let scribe = server.bifrost_scribe().expect("the server owns a Scribe");
    scribe.flush_writable_for_test().await.expect("freezes");
    super::support::await_persistence_drained(&scribe).await;
    assert_composite_reads(&client, &table, "staged").await;
    drop(scribe);

    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("restarts");
    let client = endpoint_client(&server, &key);
    assert_composite_reads(&client, &table, "restored staged").await;

    server.flush_bifrost().await.expect("publishes");
    assert_eq!(
        published_rows(&server, tenant, &name).await,
        COMPOSITE_ROWS as u64
    );
    assert_composite_reads(&client, &table, "published").await;

    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("restarts");
    let client = endpoint_client(&server, &key);
    super::support::append_batch(&client, &table, batch_id, &composite_batch())
        .await
        .expect("a resent acknowledged batch is acknowledged");
    server.flush_bifrost().await.expect("drains");
    assert_composite_reads(&client, &table, "resent").await;
    assert_eq!(
        published_rows(&server, tenant, &name).await,
        COMPOSITE_ROWS as u64
    );
    server.shutdown().await.expect("the server drains cleanly");

    let cluster = WyrdTestCluster::start_spec(BifrostClusterSpec::two_mixed())
        .await
        .expect("the two-pod cluster starts");
    let writer = cluster.server(0).expect("pod 0");
    let reader = cluster.server(1).expect("pod 1");
    let tenant = writer.data_tenant_id();
    let table = register_composite_table(writer, tenant, &unique_table("composite_peer")).await;
    let writer_client = tenant_client(writer, tenant).await;
    let reader_client = tenant_client(reader, tenant).await;
    super::support::append_batch(
        &writer_client,
        &table,
        uuid::Uuid::now_v7(),
        &composite_batch(),
    )
    .await
    .expect("the peer batch is acknowledged");
    assert_composite_reads(&reader_client, &table, "peer active").await;
    let scribe = writer.bifrost_scribe().expect("pod 0 owns a Scribe");
    scribe.flush_writable_for_test().await.expect("freezes");
    super::support::await_persistence_drained(&scribe).await;
    assert_composite_reads(&reader_client, &table, "peer staged").await;
    writer.flush_bifrost().await.expect("publishes");
    assert_composite_reads(&reader_client, &table, "peer published").await;
}

/// A batch accepted before a sort-order revision keeps that revision through
/// staging, restart, and publication, while a batch admitted after it is
/// written under the new one; a retry at its original table version across
/// the revision, warm and after restart, is acknowledged without a duplicate
/// row, a new batch at the superseded version is a typed version conflict,
/// and a changed payload under the same id is refused. A further Bloom-only
/// revision keeps the original-version retry acknowledged. The accepted id sent
/// under the current version writes a provisional WAL attempt the fence
/// refuses; replay after restart suppresses it and the original retry still
/// acknowledges.
///
/// # Panics
///
/// Panics when a row is missing or duplicated, a retry is misjudged, or a
/// published object names the wrong sort order.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn accepted_batch_revision_survives_alteration_and_restart() {
    let data_root = tempfile::tempdir().expect("durable Bifrost data root");
    let builder = || {
        wyrd_testing::WyrdTestServer::builder()
            .with_durable_bifrost_data_root(data_root.path().to_path_buf())
    };
    let server = builder().start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let name = unique_table("accepted_revision");
    let table = register_composite_table(&server, tenant, &name).await;
    let table_ref = bifrost_oracle::catalog::TableRef::new(BifrostNamespace::Datasets, &name);
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    let accepted = uuid::Uuid::now_v7();
    super::support::append_batch(&client, &table, accepted, &composite_batch())
        .await
        .expect("the first batch is acknowledged");
    let scribe = server.bifrost_scribe().expect("the server owns a Scribe");
    scribe.flush_writable_for_test().await.expect("freezes");
    super::support::await_persistence_drained(&scribe).await;
    drop(scribe);

    let revised = server.commit_sort_revision(tenant, &table_ref).await;
    let original = wyrd_spec::vala::ids::TableVersion::INITIAL;
    super::support::append_batch_at(&client, &table, original, accepted, &composite_batch())
        .await
        .expect("a retry at its original version across the revision is acknowledged");
    server
        .commit_bloom_revision(tenant, &table_ref, &["customer"])
        .await;
    super::support::append_batch_at(&client, &table, original, accepted, &composite_batch())
        .await
        .expect("a retry at its original version across the Bloom revision is acknowledged");
    let stale = super::support::append_batch_at(
        &client,
        &table,
        original,
        uuid::Uuid::now_v7(),
        &composite_batch(),
    )
    .await
    .expect_err("a new batch at the superseded version is refused");
    assert_eq!(
        stale.code(),
        "WYRD_VALA_409_BIFROST_TABLE_VERSION_CONFLICT",
        "{stale}"
    );
    let later = shifted(&composite_batch(), COMPOSITE_ROWS);
    super::support::append_batch(&client, &table, uuid::Uuid::now_v7(), &later)
        .await
        .expect("the post-revision batch is acknowledged");
    let all: Vec<i64> = (0..2 * COMPOSITE_ROWS).collect();
    let read_all = |client: wyrd_client::WyrdClient| {
        let table = table.clone();
        async move {
            super::support::read_sql(
                &client,
                &format!("SELECT value FROM {table} ORDER BY value"),
            )
            .await
        }
    };
    assert_eq!(
        read_all(client).await,
        all,
        "active and staged rows read once"
    );

    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("restarts");
    let client = endpoint_client(&server, &key);
    assert_eq!(
        read_all(client.clone()).await,
        all,
        "restored rows read once"
    );
    super::support::append_batch_at(&client, &table, original, accepted, &composite_batch())
        .await
        .expect("a retry at its original version after restart is acknowledged");
    server.flush_bifrost().await.expect("publishes");
    assert_eq!(
        read_all(client.clone()).await,
        all,
        "published rows read once"
    );

    let mut rows_by_order = std::collections::BTreeMap::new();
    for file in server
        .published_hot_files_for_test(tenant, BifrostNamespace::Datasets.as_str(), &name)
        .await
        .expect("published hot files are inspectable")
    {
        *rows_by_order
            .entry(file.promotion_record.sort_order_id)
            .or_insert(0_u64) += file.row_count;
    }
    assert_eq!(
        rows_by_order,
        std::collections::BTreeMap::from([
            (
                bifrost_oracle::catalog::layout::BIFROST_SORT_ORDER_ID,
                COMPOSITE_ROWS as u64
            ),
            (revised, COMPOSITE_ROWS as u64),
        ]),
        "each batch publishes under the sort order it was accepted under"
    );
    assert!(
        super::support::append_batch_at(
            &client,
            &table,
            original,
            accepted,
            &shifted(&composite_batch(), 1)
        )
        .await
        .is_err(),
        "a changed payload under an accepted batch id is refused"
    );
    assert_eq!(
        read_all(client.clone()).await,
        all,
        "the refusal stores nothing"
    );

    let current = original
        .next()
        .and_then(wyrd_spec::vala::ids::TableVersion::next)
        .expect("the Bloom revision is version 3");
    assert!(
        super::support::append_batch_at(&client, &table, current, accepted, &composite_batch())
            .await
            .is_err(),
        "the accepted id under another version is refused after its provisional WAL attempt"
    );
    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("replay suppresses the provisional attempt the fence never accepted");
    let client = endpoint_client(&server, &key);
    assert_eq!(
        read_all(client.clone()).await,
        all,
        "the provisional attempt restores no rows"
    );
    super::support::append_batch_at(&client, &table, original, accepted, &composite_batch())
        .await
        .expect("the original retry is still acknowledged");
    assert_eq!(read_all(client).await, all, "and still stores nothing new");
}

/// Rows written under two partition specs and read after an ID-preserving
/// rename and a nullable addition: every source — published, staged, active,
/// and restored — answers exact time, equality, null, and membership filters
/// by stable field id, reads the added column as null, and stays invisible to
/// another tenant. After the revision the description names the new columns,
/// a batch spelled with them is written, and a spec-1 batch retried at its
/// original version is still acknowledged once; the replaced column name, a
/// mistyped added column, a null in a required column the sender declared
/// nullable, and changed content under the accepted id are refused.
///
/// # Panics
///
/// Panics when any read differs, the added column is not null, another
/// tenant reads the table, the evolved batch or the original retry is
/// refused, or a refusal stores a row.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn mixed_runtime_specifications_preserve_rows_and_pins() {
    let data_root = tempfile::tempdir().expect("durable Bifrost data root");
    let builder = || {
        wyrd_testing::WyrdTestServer::builder()
            .with_durable_bifrost_data_root(data_root.path().to_path_buf())
    };
    let server = builder().start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let name = unique_table("mixed_specs");
    let table = register_composite_table(&server, tenant, &name).await;
    let table_ref = bifrost_oracle::catalog::TableRef::new(BifrostNamespace::Datasets, &name);
    let key = tenant_key(&server, tenant).await;
    let client = endpoint_client(&server, &key);
    super::support::append_batch(&client, &table, uuid::Uuid::now_v7(), &composite_batch())
        .await
        .expect("the spec-0 batch is acknowledged");
    server.flush_bifrost().await.expect("publishes");

    server.commit_spec_revision(tenant, &table_ref).await;
    super::support::append_batch(
        &client,
        &table,
        uuid::Uuid::now_v7(),
        &shifted(&composite_batch(), COMPOSITE_ROWS),
    )
    .await
    .expect("the staged spec-1 batch is acknowledged");
    let scribe = server.bifrost_scribe().expect("the server owns a Scribe");
    scribe.flush_writable_for_test().await.expect("freezes");
    super::support::await_persistence_drained(&scribe).await;
    drop(scribe);
    let active = uuid::Uuid::now_v7();
    let active_batch = shifted(&composite_batch(), 2 * COMPOSITE_ROWS);
    super::support::append_batch(&client, &table, active, &active_batch)
        .await
        .expect("the active spec-1 batch is acknowledged");

    server.commit_schema_revision(tenant, &table_ref).await;
    assert_mixed_reads(&client, &table, "published, staged, and active").await;
    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("restarts");
    let client = endpoint_client(&server, &key);
    assert_mixed_reads(&client, &table, "restored").await;
    server.flush_bifrost().await.expect("publishes");
    assert_mixed_reads(&client, &table, "published").await;

    let described = wyrd_client::Bifrost::query_only(&client)
        .describe_table("bifrost.datasets", &name)
        .await
        .expect("the evolved table describes");
    let spec_revision = wyrd_spec::vala::ids::TableVersion::INITIAL
        .next()
        .expect("the spec revision is version 2");
    let current = spec_revision
        .next()
        .expect("the schema revision is version 3");
    assert_eq!(described.table_version, current);
    assert_eq!(
        described
            .user_fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>(),
        ["event_time", "client", "shard", "value", "note"],
        "the description is the selected version's native schema"
    );
    let evolved = evolved_batch(&shifted(&composite_batch(), 3 * COMPOSITE_ROWS));
    super::support::append_batch_at(&client, &table, current, uuid::Uuid::now_v7(), &evolved)
        .await
        .expect("a new batch under the renamed and added columns is acknowledged");
    super::support::append_batch_at(&client, &table, spec_revision, active, &active_batch)
        .await
        .expect("the spec-1 batch retried at its original version is acknowledged");
    for (refused, why) in [
        (
            &shifted(&composite_batch(), 4 * COMPOSITE_ROWS),
            "the replaced column name",
        ),
        (
            &mistyped_note(&evolved),
            "a value of the wrong type for the added column",
        ),
    ] {
        let error = super::support::append_batch_at(
            &client,
            &table,
            current,
            uuid::Uuid::now_v7(),
            refused,
        )
        .await
        .expect_err(why);
        assert_eq!(
            error.code(),
            "WYRD_VALA_409_BIFROST_FINGERPRINT_MISMATCH",
            "{why}: {error}"
        );
    }
    let error = super::support::append_batch_at(
        &client,
        &table,
        current,
        uuid::Uuid::now_v7(),
        &null_value(&evolved),
    )
    .await
    .expect_err("a null in the required `value` column is refused");
    assert_eq!(
        error.code(),
        "WYRD_VALA_400_OTLP_REQUEST_MALFORMED",
        "a sender-nullable field cannot carry a null into a required column: {error}"
    );
    assert!(
        super::support::append_batch_at(
            &client,
            &table,
            spec_revision,
            active,
            &shifted(&active_batch, 1)
        )
        .await
        .is_err(),
        "changed content under the accepted spec-1 id is refused"
    );
    server.flush_bifrost().await.expect("publishes");
    let evolved_rows: Vec<i64> = (3 * COMPOSITE_ROWS..4 * COMPOSITE_ROWS).collect();
    for (filter, expected) in [
        ("TRUE", (0..4 * COMPOSITE_ROWS).collect::<Vec<_>>()),
        ("note IS NOT NULL", evolved_rows.clone()),
        (
            "note = 'evolved' AND client = 'a'",
            evolved_rows
                .iter()
                .copied()
                .filter(|value| value % COMPOSITE_ROWS % 3 == 0)
                .collect(),
        ),
    ] {
        assert_eq!(
            super::support::read_sql(
                &client,
                &format!("SELECT value FROM {table} WHERE {filter} ORDER BY value")
            )
            .await,
            expected,
            "evolved: `{filter}` returns each matching row once"
        );
    }

    let neighbour = server
        .seed_tenant("mixed-specs-neighbour")
        .await
        .expect("the neighbour tenant is seeded");
    let foreign = tenant_client(&server, neighbour).await;
    let refused = match wyrd_client::Bifrost::query_only(&foreign)
        .query(&BifrostQueryRequest {
            params: Vec::new(),
            sql: format!("SELECT value FROM {table}"),
            deadline_ms: Some(120_000),
            profile: false,
            row_limit: None,
        })
        .await
    {
        Err(_) => true,
        Ok(mut stream) => {
            while let Ok(Some(_)) = stream.next_batch().await {}
            stream.terminal().map(|terminal| terminal.outcome)
                != Some(wyrd_spec::vala::api::QueryTerminalOutcome::Success)
        }
    };
    assert!(refused, "another tenant never reads the table");
}

/// Re-spells a composite batch under the schema revision: `customer` sent as
/// `client` and the added `note` set to `evolved` on every row.
///
/// # Panics
///
/// Panics when `batch` is not a composite batch.
fn evolved_batch(batch: &RecordBatch) -> RecordBatch {
    let mut fields: Vec<Field> = batch
        .schema()
        .fields()
        .iter()
        .map(|field| match field.name().as_str() {
            "customer" => field.as_ref().clone().with_name("client"),
            _ => field.as_ref().clone(),
        })
        .collect();
    fields.push(Field::new("note", DataType::Utf8, true));
    let mut columns = batch.columns().to_vec();
    columns.push(Arc::new(arrow::array::StringArray::from(vec![
        "evolved";
        batch
            .num_rows(
            )
    ])));
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("evolved batch")
}

/// Replaces an evolved batch's `note` with an `Int64` column, a type the
/// revision did not add.
///
/// # Panics
///
/// Panics when `batch` is not an evolved batch.
fn mistyped_note(batch: &RecordBatch) -> RecordBatch {
    let note = batch
        .schema()
        .index_of("note")
        .expect("evolved batch has note");
    let mut fields: Vec<Field> = batch
        .schema()
        .fields()
        .iter()
        .map(|field| field.as_ref().clone())
        .collect();
    fields[note] = Field::new("note", DataType::Int64, true);
    let mut columns = batch.columns().to_vec();
    columns[note] = Arc::new(Int64Array::from(vec![0_i64; batch.num_rows()]));
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("mistyped batch")
}

/// Re-declares an evolved batch's required `value` as nullable and nulls its
/// first row: a stream valid under its own schema, not the table's.
///
/// # Panics
///
/// Panics when `batch` is not an evolved batch.
fn null_value(batch: &RecordBatch) -> RecordBatch {
    let value = batch
        .schema()
        .index_of("value")
        .expect("evolved batch has value");
    let mut fields: Vec<Field> = batch
        .schema()
        .fields()
        .iter()
        .map(|field| field.as_ref().clone())
        .collect();
    fields[value] = Field::new("value", DataType::Int64, true);
    let mut columns = batch.columns().to_vec();
    columns[value] = Arc::new(Int64Array::from_iter(
        (0_i64..)
            .take(batch.num_rows())
            .map(|row| (row > 0).then_some(row)),
    ));
    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("null-value batch")
}

/// Requires the three mixed-spec batches once each, by their renamed column,
/// with the added column null everywhere.
///
/// # Panics
///
/// Panics when any read differs.
async fn assert_mixed_reads(client: &wyrd_client::WyrdClient, table: &str, stage: &str) {
    let all: Vec<i64> = (0..3 * COMPOSITE_ROWS).collect();
    let pick = |keep: fn(i64) -> bool| {
        all.iter()
            .copied()
            .filter(|value| keep(*value % COMPOSITE_ROWS))
            .collect::<Vec<_>>()
    };
    for (filter, expected) in [
        ("TRUE", all.clone()),
        ("note IS NULL", all.clone()),
        ("note IS NOT NULL", Vec::new()),
        ("client IS NULL", pick(|row| row % 3 == 2)),
        ("client = 'a'", pick(|row| row % 3 == 0)),
        ("client IN ('a', 'b')", pick(|row| row % 3 != 2)),
        ("shard = 3", pick(|row| row % 5 == 3)),
        (
            &*format!(
                "event_time >= to_timestamp_micros({})",
                composite_first_hour_micros() + COMPOSITE_HOUR_MICROS
            ),
            pick(|row| row % 2 == 1),
        ),
    ] {
        assert_eq!(
            super::support::read_sql(
                client,
                &format!("SELECT value FROM {table} WHERE {filter} ORDER BY value")
            )
            .await,
            expected,
            "{stage}: `{filter}` returns each matching row once"
        );
    }
}

/// Every `(value, to_json(v), sub_principal_id)` row of `table`, in value order.
///
/// # Panics
///
/// Panics when the read fails or does not reach a successful terminal.
async fn attributed_documents(
    client: &wyrd_client::WyrdClient,
    table: &str,
) -> Vec<(i64, String, String)> {
    let mut stream = wyrd_client::Bifrost::query_only(client)
        .query(&BifrostQueryRequest {
            params: Vec::new(),
            sql: format!(
                "SELECT value, to_json(v) AS v, CAST(sub_principal_id AS VARCHAR) AS principal \
                 FROM {table} ORDER BY value"
            ),
            deadline_ms: Some(120_000),
            profile: false,
            row_limit: None,
        })
        .await
        .expect("the public query starts");
    let mut batches = Vec::new();
    while let Some(batch) = stream
        .next_batch()
        .await
        .expect("the public query reaches its successful terminal")
    {
        batches.push(batch);
    }
    let text = |name: &str| {
        batches
            .iter()
            .flat_map(|batch| {
                let column = arrow::compute::cast(
                    batch.column_by_name(name).expect("the selected column"),
                    &DataType::Utf8,
                )
                .expect("the column renders as text");
                let column = column
                    .as_any()
                    .downcast_ref::<arrow::array::StringArray>()
                    .expect("Utf8 text")
                    .clone();
                (0..column.len())
                    .map(|row| column.value(row).to_owned())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };
    int_values(&batches, "value")
        .into_iter()
        .zip(text("v"))
        .zip(text("principal"))
        .map(|((value, document), principal)| (value, document, principal))
        .collect()
}

/// The shredded Variant member names of each published object of `name`.
///
/// # Panics
///
/// Panics when an object cannot be listed, read, or parsed.
async fn published_shredded_members(
    server: &wyrd_testing::WyrdTestServer,
    tenant: wyrd_spec::DataTenantId,
    name: &str,
) -> Vec<std::collections::BTreeSet<String>> {
    let mut objects = Vec::new();
    for file in server
        .published_hot_files_for_test(tenant, BifrostNamespace::Datasets.as_str(), name)
        .await
        .expect("published hot files are inspectable")
    {
        let (run, _copy) = super::support::published_run(server, tenant, &file.object_key).await;
        let stored = run
            .stored_schema()
            .expect("the published object's stored schema reads");
        let members = match stored.field_with_name("v").map(Field::data_type) {
            Ok(DataType::Struct(children)) => children
                .find("typed_value")
                .map(|(_, typed)| match typed.data_type() {
                    DataType::Struct(members) => {
                        members.iter().map(|member| member.name().clone()).collect()
                    }
                    _ => std::collections::BTreeSet::new(),
                })
                .unwrap_or_default(),
            _ => std::collections::BTreeSet::new(),
        };
        objects.push(members);
    }
    objects
}

/// Evolving Variant evidence stays exact through learned, cold, and mixed claims.
///
/// One writer publishes `{a, b}` documents, so the claim learns a layout that
/// shreds `a`, then stages more of that distribution in the learned layout.
/// The pod restarts on its retained root, losing the learned layout, and a
/// second writer stages a changed distribution whose `c` member nests a list,
/// staged cold. Publication merges the learned and the cold runs in one claim.
/// Active, staged, restored, published, and restarted reads return every
/// document once, in order, under its writer's principal; every published
/// object shreds `a`; a selective read on `a` returns its one row; and another
/// tenant's table of the same name reads none of the rows.
///
/// # Panics
///
/// Panics when a read, a published layout, an attribution, or the tenant
/// boundary differs from what was written.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn learned_layout_evolution_preserves_published_evidence() {
    let data_root = tempfile::tempdir().expect("durable Bifrost data root");
    let builder = || {
        wyrd_testing::WyrdTestServer::builder()
            .with_durable_bifrost_data_root(data_root.path().to_path_buf())
    };
    let server = builder().start_bound().await.expect("the pod starts");
    let tenant = server.data_tenant_id();
    let name = unique_table("learned_evolution");
    let request = |tenant| bifrost_oracle::catalog::CreateTableRequest {
        table: bifrost_oracle::catalog::TableRef::new(BifrostNamespace::Datasets, &name),
        user_fields: vec![
            Field::new("value", DataType::Int64, false),
            wyrd_types::variant::variant_field("v", true),
        ],
        tenant,
        attribution: wyrd_spec::auth::Attribution::unresolved(),
        physical_layout: None,
    };
    server
        .create_bifrost_table_for_test(request(tenant))
        .await
        .expect("the catalog registers the Variant table");
    let table = format!("{}.{name}", BifrostNamespace::Datasets.as_str());
    let first_key = tenant_key(&server, tenant).await;
    let second_key = tenant_key(&server, tenant).await;
    let document = |generation: i64, value: i64| match generation {
        0 => format!(r#"{{"a":{value},"b":"s{value}"}}"#),
        1 => format!(r#"{{"a":{value},"b":"t{value}"}}"#),
        _ => format!(r#"{{"a":{value},"c":{{"d":[{value},"x"]}}}}"#),
    };
    let mut written = Vec::new();
    let mut append = async |client: &wyrd_client::WyrdClient, generation: i64| {
        let rows = (generation * 300..(generation + 1) * 300)
            .map(|value| (value, document(generation, value)))
            .collect::<Vec<_>>();
        let batch = super::recovery::variant_batch(
            &rows
                .iter()
                .map(|(value, json)| (*value, json.as_str()))
                .collect::<Vec<_>>(),
        );
        super::support::append_batch(client, &table, uuid::Uuid::now_v7(), &batch)
            .await
            .expect("the Variant append is acknowledged");
        written.extend(rows);
        written.clone()
    };
    let exact = async |client: &wyrd_client::WyrdClient, written: &[(i64, String)], stage: &str| {
        let read = attributed_documents(client, &table).await;
        assert_eq!(
            read.iter()
                .map(|(value, document, _)| (*value, document.clone()))
                .collect::<Vec<_>>(),
            written,
            "{stage}: every document reads back once, in order, unchanged"
        );
        read.into_iter()
            .map(|(_, _, principal)| principal)
            .collect::<Vec<_>>()
    };
    let stage = async |server: &wyrd_testing::WyrdTestServer| {
        let scribe = server.bifrost_scribe().expect("the pod owns a Scribe");
        scribe
            .flush_writable_for_test()
            .await
            .expect("every writable bucket freezes");
        super::support::await_persistence_drained(&scribe).await;
    };

    let first = endpoint_client(&server, &first_key);
    let learned = append(&first, 0).await;
    exact(&first, &learned, "active").await;
    server
        .flush_bifrost()
        .await
        .expect("the first claim publishes");
    let layouts = published_shredded_members(&server, tenant, &name).await;
    assert!(
        !layouts.is_empty() && layouts.iter().all(|members| members.contains("a")),
        "the first claim learns a layout shredding `a`: {layouts:?}"
    );
    exact(&first, &learned, "published").await;
    let matching = append(&first, 1).await;
    stage(&server).await;
    exact(&first, &matching, "staged in the learned layout").await;

    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("the pod restarts on its retained root");
    let first = endpoint_client(&server, &first_key);
    exact(&first, &matching, "restored").await;
    let second = endpoint_client(&server, &second_key);
    let changed = append(&second, 2).await;
    exact(&second, &changed, "active beside staged").await;
    stage(&server).await;
    exact(&second, &changed, "staged cold").await;

    server
        .flush_bifrost()
        .await
        .expect("the mixed claim publishes");
    assert_eq!(published_rows(&server, tenant, &name).await, 900);
    let layouts = published_shredded_members(&server, tenant, &name).await;
    assert!(
        layouts.len() >= 2 && layouts.iter().all(|members| members.contains("a")),
        "every published object shreds `a`: {layouts:?}"
    );
    let principals = exact(&first, &changed, "mixed claim published").await;
    assert!(
        principals[..600]
            .iter()
            .all(|principal| *principal == principals[0])
            && principals[600..]
                .iter()
                .all(|principal| *principal == principals[600])
            && principals[0] != principals[600],
        "each row keeps its writer's principal"
    );
    for probe in [150, 450, 750] {
        assert_eq!(
            super::support::read_sql(
                &first,
                &format!("SELECT value FROM {table} WHERE CAST(v->>'a' AS BIGINT) = {probe}")
            )
            .await,
            vec![probe],
            "a selective read on the learned member returns its row"
        );
    }

    let server = Box::pin(server.restart_bound(builder()))
        .await
        .expect("the pod restarts after publication");
    let first = endpoint_client(&server, &first_key);
    assert_eq!(
        exact(&first, &changed, "republished").await,
        principals,
        "attribution survives the restart"
    );
    let other = server
        .seed_tenant(&unique_table("learned_isolation"))
        .await
        .expect("a second tenant is seeded");
    server
        .create_bifrost_table_for_test(request(other))
        .await
        .expect("the second tenant registers the same table name");
    assert!(
        attributed_documents(&tenant_client(&server, other).await, &table)
            .await
            .is_empty(),
        "another tenant reads none of the rows"
    );
    server.shutdown().await.expect("the server drains cleanly");
}

/// A workspace selected beside an issued bearer is checked on native ingest
/// before any data is accepted, even through a table configuration resolved
/// earlier, so no HTTP describe stands in for the check.
///
/// A Service in workspace A registers a table, and its resolved
/// configuration is reused by three bearer clients holding A's token: one
/// selecting A, one selecting another live workspace B, and one selecting
/// none. Their HTTP base is a recorder that answers nothing, so every
/// observation is the native gRPC path alone: no describe, no `/auth/tenant`
/// discovery, and no other endpoint is ever contacted. The A and unselected
/// appends are acknowledged and read back exactly; B's is refused with the
/// HTTP route check's `404` and retains no row.
///
/// # Panics
///
/// Panics when a matching append is refused, the conflicting append is
/// accepted or leaves a row, the refusal is not the tenant mismatch, or any
/// client contacts its HTTP base.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn native_ingest_checks_the_selected_workspace() {
    use wyrd_client::Bifrost;
    use wyrd_client::bifrost::{BifrostOptions, Correlation, TableConfig};

    let server = start_scribe_server().await;
    let slug = server.pg_fixture().tenant_slug().to_owned();
    let other = format!(
        "selected-{}",
        &uuid::Uuid::now_v7().simple().to_string()[24..]
    );
    server.seed_tenant(&other).await.expect("second workspace");
    let key = tenant_key(&server, server.data_tenant_id()).await;
    let owner = endpoint_client(&server, &key);
    let fqn = format!("bifrost.datasets.{}", unique_table("selection"));
    let registered = Bifrost::connect_with(
        &owner,
        BifrostOptions {
            table: Some(TableConfig::from_arrow(&fqn, value_schema()).expect("declared table")),
            ..BifrostOptions::default()
        },
    )
    .await
    .expect("the owner connects");
    registered.register().await.expect("register the table");
    let resolved = registered.table().expect("the registered configuration");
    assert!(resolved.resolved().is_some(), "registration resolved it");
    let bearer = server.exchange_api_key(&key).await.expect("A's bearer");

    let recorder = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("HTTP recorder");
    let unused_http = format!("http://{}", recorder.local_addr().expect("address"));
    let contacted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&contacted);
    let recording = tokio::spawn(async move {
        while recorder.accept().await.is_ok() {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });

    let append = async |selected: Option<&str>, values: &[i64]| {
        let client = wyrd_client::WyrdClient::with_config(ClientConfig {
            grpc: GrpcConfig {
                endpoint: server.grpc_url().expect("bound gRPC URL"),
                connect_retries: 0,
                ..GrpcConfig::default()
            },
            http: HttpConfig {
                base_url: unused_http.clone(),
                ..HttpConfig::default()
            },
            credential: Some(secrecy::SecretString::from(bearer.clone())),
            tenant: selected.map(str::to_owned),
            ..ClientConfig::default()
        })
        .expect("bearer client");
        let writer = Bifrost::connect_with(&client, BifrostOptions::default())
            .await
            .expect("the bearer connects");
        writer.use_table(resolved.clone());
        for value in values {
            writer
                .insert(
                    format!(r#"{{"value": {value}}}"#).into_bytes(),
                    Correlation::default(),
                )
                .expect("queued");
        }
        let outcome = writer.flush().await;
        drop(writer.shutdown().await);
        outcome
    };

    append(Some(&slug), &[11, 12])
        .await
        .expect("the bearer's own workspace is acknowledged");
    let refused = append(Some(&other), &[21, 22])
        .await
        .expect_err("another workspace is refused");
    let refused = wyrd_spec::error::WyrdError::from(&refused);
    assert_eq!(refused.code(), "WYRD_SPEC_404_NOT_FOUND", "{refused:?}");
    append(None, &[31])
        .await
        .expect("an unselected bearer keeps its own workspace");

    assert_eq!(
        contacted.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "native ingest made no HTTP describe, discovery, or other probe"
    );
    recording.abort();
    let mut values = read_values(&owner, &fqn).await;
    values.sort_unstable();
    assert_eq!(
        values,
        vec![11, 12, 31],
        "only the accepted rows are retained"
    );
    server.shutdown().await.expect("the server drains cleanly");
}

/// Native ingest without a workspace selection never waits on the tenant
/// directory, even when its caller's authority is cold.
///
/// A table is registered, then the pod restarts, so its authority and route
/// state are empty. A User signed in through the production login grant
/// appends with no selection. Its admission loads the tenant's authority,
/// its append is acknowledged through the write path, and no statement in
/// either reads `platform.tenants`; the route stays unbound in memory. The
/// row reads back exactly.
///
/// # Panics
///
/// Panics when the restarted pod is not cold, the append is refused, the
/// authorization or append work is not observed, a directory statement is
/// issued, or the row does not read back.
#[tokio::test]
#[ignore = "requires Postgres and object storage"]
async fn cold_native_ingest_reads_no_directory() {
    use wyrd_client::Bifrost;
    use wyrd_client::bifrost::{BifrostOptions, Correlation, TableConfig};
    use wyrd_testing::{Bootstrap, StatementCapture, WyrdTestServer};

    let capture = StatementCapture::installed(&["grpc.native.admission", "bifrost.gate.write"]);
    let server = start_scribe_server().await;
    let tenant = server.data_tenant_id();
    let key = tenant_key(&server, tenant).await;
    let owner = endpoint_client(&server, &key);
    let fqn = format!("bifrost.datasets.{}", unique_table("cold_native"));
    let registered = Bifrost::connect_with(
        &owner,
        BifrostOptions {
            table: Some(TableConfig::from_arrow(&fqn, value_schema()).expect("declared table")),
            ..BifrostOptions::default()
        },
    )
    .await
    .expect("the owner connects");
    registered.register().await.expect("register the table");
    let resolved = registered.table().expect("the registered configuration");

    let server = server
        .restart_bound(WyrdTestServer::builder())
        .await
        .expect("the pod restarts");
    let Bootstrap::User { jwt, .. } = server
        .bootstrap_user("cold-native", &["admin"])
        .await
        .expect("a signed-in User")
    else {
        panic!("user bootstrap returned a machine principal");
    };
    let authority = &server.state().auth.authority;
    assert!(authority.cached(tenant).is_none(), "authority starts cold");
    assert!(
        authority.bound_route(tenant).is_none(),
        "route starts unbound"
    );
    capture.take();

    let client = wyrd_client::WyrdClient::with_config(ClientConfig {
        grpc: GrpcConfig {
            endpoint: server.grpc_url().expect("bound gRPC URL"),
            connect_retries: 0,
            ..GrpcConfig::default()
        },
        http: HttpConfig {
            base_url: server.base_url().expect("bound HTTP URL").to_owned(),
            ..HttpConfig::default()
        },
        credential: Some(secrecy::SecretString::from(jwt)),
        ..ClientConfig::default()
    })
    .expect("bearer client");
    let writer = Bifrost::connect_with(&client, BifrostOptions::default())
        .await
        .expect("the bearer connects");
    writer.use_table(resolved);
    writer
        .insert(br#"{"value": 41}"#.to_vec(), Correlation::default())
        .expect("queued");
    writer
        .flush()
        .await
        .expect("the cold append is acknowledged");
    drop(writer.shutdown().await);

    let statements = capture.take();
    assert!(
        statements
            .iter()
            .any(|(span, sql)| span == "grpc.native.admission"
                && sql.contains("auth_authorization_revisions")),
        "admission loads the cold authority: {statements:?}"
    );
    assert!(
        statements
            .iter()
            .any(|(span, _)| span == "bifrost.gate.write"),
        "the append coordinates through the write path: {statements:?}"
    );
    assert!(
        !statements
            .iter()
            .any(|(_, sql)| sql.contains("platform.tenants")),
        "no route-directory statement: {statements:?}"
    );
    assert!(
        authority.bound_route(tenant).is_none(),
        "no route was resolved"
    );
    let reader = endpoint_client(&server, &key);
    assert_eq!(read_values(&reader, &fqn).await, vec![41]);
    server.shutdown().await.expect("the server drains cleanly");
}
