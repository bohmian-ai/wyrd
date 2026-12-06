//! Shared fixtures and helpers for the Oracle journey modules.
//!
//! Every item here is used by more than one module of the `oracle` binary.
//! A helper used by exactly one module lives in that module instead, so that
//! reading a journey does not mean reading this file first. Contains no
//! tests.

use arrow::array::{
    ArrayRef, FixedSizeBinaryArray, Int64Array, StringArray, TimestampMicrosecondArray,
};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use chrono::Utc;
use object_store::ObjectStoreExt as _;
use sha2::{Digest as _, Sha256};
use std::sync::Arc;
use std::time::Duration;
use vala_bifrost_redux::catalog::{CreateTableRequest, TableRef, TenantTableBinding};
use vala_bifrost_redux::namespaces::BifrostNamespace;
use vala_bifrost_redux::oracle::analytical::AnalyticalLiveInspection;
use vala_bifrost_redux::tables::managed_columns::ensure_managed_columns;
use vala_bifrost_redux::vortex::{BifrostVortexWriter, VORTEX_EXTENSION};
use wyrd_client::WyrdClient;
use wyrd_client::config::ClientConfig;
use wyrd_client::transport::{GrpcConfig, HttpConfig};
use wyrd_runtime::permission::PermissionSet;
use wyrd_runtime::{Permission, Principal, PrincipalKind};
use wyrd_spec::DataTenantId;
use wyrd_spec::auth::PrincipalId;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::{AuthMethod, BifrostQueryRequest, PhysicalLayoutWire};
use wyrd_testing::Bootstrap;
use wyrd_testing::bifrost::WyrdTestCluster;
use wyrd_testing::bifrost::write::BifrostWriter;

/// Boxed error carried by every journey helper that can fail.
pub(crate) type JourneyError = Box<dyn std::error::Error + Send + Sync>;

/// Sums every metric sample matching one production family across all labels.
pub(crate) fn sum_metric(
    delta: &wyrd_testing::bifrost::telemetry::BifrostTelemetryDelta,
    family: &str,
) -> f64 {
    delta
        .metrics
        .iter()
        .filter(|sample| sample.family == family)
        .map(|sample| sample.value)
        .sum()
}
/// Sums one production family's samples of `kind` carrying every label pair.
///
/// An empty `labels` slice sums the whole family of that kind, which is how a
/// journey reads a total or proves a family stayed silent.
pub(crate) fn metric_value(
    delta: &wyrd_testing::bifrost::telemetry::BifrostTelemetryDelta,
    family: &str,
    kind: wyrd_testing::bifrost::telemetry::BifrostMetricKind,
    labels: &[(&str, &str)],
) -> f64 {
    delta
        .metrics
        .iter()
        .filter(|sample| {
            sample.family == family
                && sample.kind == kind
                && labels
                    .iter()
                    .all(|(key, value)| sample.labels.get(*key).map(String::as_str) == Some(*value))
        })
        .map(|sample| sample.value)
        .sum()
}

/// Waits until every named span has finished since `checkpoint`.
///
/// A streamed query's spans close when the server drops the response stream,
/// which can follow the client's terminal frame by a scheduler turn. Polling
/// the non-consuming span read keeps the single delta that follows exact.
///
/// # Errors
/// Returns an error naming the spans still open after the bound.
pub(crate) async fn wait_for_spans(
    telemetry: &wyrd_testing::bifrost::telemetry::BifrostTelemetryCapture,
    checkpoint: &wyrd_testing::bifrost::telemetry::BifrostTelemetryCheckpoint,
    names: &[&str],
) -> Result<(), JourneyError> {
    for _ in 0..500 {
        let finished = telemetry.spans_since(checkpoint);
        if names
            .iter()
            .all(|name| finished.iter().any(|span| span.name == *name))
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Err(format!("spans {names:?} never finished").into())
}

/// Register one tenant-owned Redux table with the [`journey_schema`] fields.
///
/// # Errors
///
/// Returns the catalog error when registration is refused.
pub(crate) async fn register_table(
    server: &wyrd_testing::WyrdTestServer,
    tenant: DataTenantId,
    table: &str,
) -> Result<(), JourneyError> {
    let fields = journey_schema()
        .fields()
        .iter()
        .map(|field| field.as_ref().clone())
        .collect();
    register_table_with(server, tenant, table, fields).await
}

/// Register one tenant-owned Redux table with `user_fields` through the
/// server-owned catalog.
///
/// # Errors
///
/// Returns the catalog error when registration is refused.
///
/// # Panics
///
/// Panics when the server composes no Bifrost catalog.
pub(crate) async fn register_table_with(
    server: &wyrd_testing::WyrdTestServer,
    tenant: DataTenantId,
    table: &str,
    user_fields: Vec<Field>,
) -> Result<(), JourneyError> {
    register(server, tenant, table, user_fields, None).await
}

/// Register one tenant-owned Redux table with the [`journey_schema`] fields
/// plus [`EVENT_TIME`], partitioned hourly on that column.
///
/// A live row placed through [`timed_schema`] then lands in the hour
/// partition its caller chose rather than the one its ingest instant names.
///
/// # Errors
///
/// Returns the catalog error when registration is refused.
///
/// # Panics
///
/// Panics when the server composes no Bifrost catalog.
pub(crate) async fn register_timed_table(
    server: &wyrd_testing::WyrdTestServer,
    tenant: DataTenantId,
    table: &str,
) -> Result<(), JourneyError> {
    let fields = timed_schema(&journey_schema())
        .fields()
        .iter()
        .map(|field| field.as_ref().clone())
        .collect();
    register(server, tenant, table, fields, Some(timed_layout())).await
}

/// Register one tenant-owned Redux table through the server-owned catalog.
///
/// The one registration path every journey table shares; `physical_layout`
/// is the caller's declaration, or `None` for the server default.
///
/// # Errors
///
/// Returns the catalog error when registration is refused.
///
/// # Panics
///
/// Panics when the server composes no Bifrost catalog.
pub(crate) async fn register(
    server: &wyrd_testing::WyrdTestServer,
    tenant: DataTenantId,
    table: &str,
    user_fields: Vec<Field>,
    physical_layout: Option<PhysicalLayoutWire>,
) -> Result<(), JourneyError> {
    server
        .state()
        .bifrost_catalog()
        .expect("Scribe composition retains the shared catalog")
        .create_table(CreateTableRequest {
            table: TableRef::new(BifrostNamespace::Bifrost, table),
            user_fields,
            tenant,
            attribution: wyrd_spec::auth::Attribution::unresolved(),
            physical_layout,
        })
        .await?;
    Ok(())
}

/// The user time column every caller-placed journey table declares.
pub(crate) const EVENT_TIME: &str = "event_time";

/// Returns the non-null microsecond UTC [`EVENT_TIME`] field.
pub(crate) fn event_time_field() -> Field {
    Field::new(
        EVENT_TIME,
        DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, Some("UTC".into())),
        false,
    )
}

/// Returns `schema` with [`event_time_field`] appended.
///
/// The registration and the batches of one caller-placed table both derive
/// from this, so the declared and written schemas cannot drift apart.
pub(crate) fn timed_schema(schema: &Schema) -> arrow::datatypes::SchemaRef {
    let mut fields = schema.fields().iter().cloned().collect::<Vec<_>>();
    fields.push(Arc::new(event_time_field()));
    Arc::new(Schema::new(fields))
}

/// Returns the hourly layout that partitions on [`EVENT_TIME`] with
/// `sort_keys` and `bloom_columns`.
pub(crate) fn timed_layout_with(
    sort_keys: Vec<wyrd_spec::vala::api::SortKeyWire>,
    bloom_columns: Vec<String>,
) -> PhysicalLayoutWire {
    PhysicalLayoutWire {
        partition_by: vec![wyrd_spec::vala::api::PartitionFieldWire::new(
            EVENT_TIME,
            wyrd_spec::vala::api::PartitionTransformWire::Hour,
        )],
        time_column: Some(EVENT_TIME.to_owned()),
        sort_keys,
        bloom_columns,
    }
}

/// Returns the hourly layout that partitions on [`EVENT_TIME`] alone.
pub(crate) fn timed_layout() -> PhysicalLayoutWire {
    timed_layout_with(Vec::new(), Vec::new())
}
/// Build one authenticated public client for the fixture tenant.
pub(crate) async fn client(
    server: &wyrd_testing::WyrdTestServer,
    name: &str,
) -> Result<WyrdClient, JourneyError> {
    client_for_tenant(server, server.data_tenant_id(), name).await
}

/// Build one authenticated public client for an explicit tenant.
pub(crate) async fn client_for_tenant(
    server: &wyrd_testing::WyrdTestServer,
    tenant: DataTenantId,
    name: &str,
) -> Result<WyrdClient, JourneyError> {
    let bootstrap = server
        .bootstrap_service_in_tenant(tenant, name, &["admin"])
        .await?;
    client_from_bootstrap(server, bootstrap)
}

/// Build a client while retaining the bootstrap principal for exact audit correlation.
pub(crate) fn client_from_bootstrap(
    server: &wyrd_testing::WyrdTestServer,
    bootstrap: Bootstrap,
) -> Result<WyrdClient, JourneyError> {
    let api_key = match bootstrap {
        Bootstrap::Machine { api_key, .. } => api_key,
        Bootstrap::User { .. } => return Err("machine bootstrap returned user".into()),
    };
    Ok(WyrdClient::with_config(ClientConfig {
        grpc: GrpcConfig {
            endpoint: server.grpc_url().ok_or("missing gRPC URL")?,
            connect_retries: 0,
            max_message_bytes: 32 * 1024 * 1024,
            ..GrpcConfig::default()
        },
        http: HttpConfig {
            base_url: server.base_url().ok_or("missing HTTP URL")?.to_owned(),
            ..HttpConfig::default()
        },
        credential: Some(api_key),
        ..ClientConfig::default()
    })?)
}
/// Builds one public client against one pod's public HTTP and gRPC listeners.
///
/// # Errors
///
/// Returns a message when the pod serves no public listener, or the client
/// configuration error.
pub(crate) fn public_client(
    node: &wyrd_testing::WyrdTestServer,
    api_key: &secrecy::SecretString,
) -> Result<WyrdClient, JourneyError> {
    Ok(WyrdClient::with_config(ClientConfig {
        grpc: GrpcConfig {
            endpoint: node
                .grpc_url()
                .ok_or("the pod serves no public gRPC listener")?,
            connect_retries: 0,
            ..GrpcConfig::default()
        },
        http: HttpConfig {
            base_url: node
                .base_url()
                .ok_or("the pod serves no public HTTP listener")?
                .to_owned(),
            ..HttpConfig::default()
        },
        credential: Some(api_key.clone()),
        ..ClientConfig::default()
    })?)
}

/// The three-column user schema every Oracle journey table registers.
///
/// `unused_payload` is the wide column no narrow query requests; it exists so
/// a projection that reaches the physical reader is visible in scanned bytes.
pub(crate) fn journey_schema() -> arrow::datatypes::SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("filter_key", DataType::Utf8, false),
        Field::new("unused_payload", DataType::Utf8, false),
    ]))
}

/// Encodes one deterministic journey row as the JSON the write door buffers.
pub(crate) fn journey_row(id: i64, filter_key: &str) -> Vec<u8> {
    serde_json::json!({
        "id": id,
        "filter_key": filter_key,
        "unused_payload": unused_payload(id),
    })
    .to_string()
    .into_bytes()
}

/// Build one authenticated write door for the fixture tenant.
pub(crate) async fn writer(
    server: &wyrd_testing::WyrdTestServer,
    name: &str,
) -> Result<BifrostWriter, JourneyError> {
    writer_for_tenant(server, server.data_tenant_id(), name).await
}

/// Build one authenticated write door for an explicit tenant.
///
/// The returned handle owns the client the journey also reads with, so the
/// write and the read provably share one credential.
pub(crate) async fn writer_for_tenant(
    server: &wyrd_testing::WyrdTestServer,
    tenant: DataTenantId,
    name: &str,
) -> Result<BifrostWriter, JourneyError> {
    writer_from_bootstrap(
        server,
        server
            .bootstrap_service_in_tenant(tenant, name, &["admin"])
            .await?,
    )
    .await
}

/// Build a write door while retaining the bootstrap principal's Card scope.
///
/// # Errors
///
/// Returns a journey error when the bootstrap is not a machine principal or
/// the authenticated ingest transport cannot connect.
pub(crate) async fn writer_from_bootstrap(
    server: &wyrd_testing::WyrdTestServer,
    bootstrap: Bootstrap,
) -> Result<BifrostWriter, JourneyError> {
    let card_ref = bootstrap
        .card_ref()
        .ok_or("machine bootstrap returned no Card scope")?
        .clone();
    let Bootstrap::Machine { api_key, .. } = bootstrap else {
        return Err("machine bootstrap returned user".into());
    };
    Ok(BifrostWriter::connect(
        ClientConfig {
            grpc: GrpcConfig {
                endpoint: server.grpc_url().ok_or("missing gRPC URL")?,
                connect_retries: 0,
                max_message_bytes: 32 * 1024 * 1024,
                ..GrpcConfig::default()
            },
            http: HttpConfig {
                base_url: server.base_url().ok_or("missing HTTP URL")?.to_owned(),
                ..HttpConfig::default()
            },
            credential: Some(api_key),
            ..ClientConfig::default()
        },
        card_ref,
    )
    .await?)
}

/// Persist one foreign-tenant physical file beneath the production provider union.
///
/// The file sits under `owner`'s prefix and file list but its seal records
/// `foreign` as its tenant, the way a misrouted write would. It is well formed
/// in every respect except that sealed tenant, including the
/// durable SHA-256 the Scribe file-list writer always publishes. That matters:
/// the Oracle refuses a hot row whose checksum is not an identity before it
/// signs a descriptor, so a checksumless row would fail closed for the wrong
/// reason and never reach the tenant invariant this fixture exists to trip.
///
/// # Errors
///
/// Returns an Arrow, Vortex, storage, tenant-SQL, or manifest persistence error.
pub(crate) async fn seed_foreign_hot_row(
    cluster: &WyrdTestCluster,
    owner: DataTenantId,
    table: &str,
    foreign: DataTenantId,
    path_tag: &str,
    node_id: uuid::Uuid,
) -> Result<(), JourneyError> {
    let table_ref = TableRef::new(BifrostNamespace::Bifrost, table);
    let binding = TenantTableBinding::resolve((owner, table_ref))?;
    let schema = Arc::new(Schema::new(ensure_managed_columns(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("filter_key", DataType::Utf8, false),
        Field::new("unused_payload", DataType::Utf8, false),
    ])));
    let principal = uuid::Uuid::now_v7().to_string();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![999_i64])) as ArrayRef,
            Arc::new(StringArray::from(vec!["foreign"])),
            Arc::new(StringArray::from(vec![unused_payload(999)])),
            Arc::new(StringArray::from(vec![None::<String>])),
            Arc::new(StringArray::from(vec![None::<String>])),
            Arc::new(StringArray::from(vec![None::<String>])),
            Arc::new(StringArray::from(vec![principal.clone()])),
            Arc::new(StringArray::from(vec![principal])),
            Arc::new(StringArray::from(vec![RequestId::now_v7().to_string()])),
            Arc::new(
                TimestampMicrosecondArray::from(vec![1_000_000_i64]).with_data_type(
                    schema
                        .field_with_name(wyrd_spec::vala::managed_columns::WYRD_INGESTED_AT)?
                        .data_type()
                        .clone(),
                ),
            ),
            Arc::new(FixedSizeBinaryArray::try_from_iter(
                [uuid::Uuid::now_v7().into_bytes()].into_iter(),
            )?),
        ],
    )?;
    let path = format!("{}/{path_tag}.{VORTEX_EXTENSION}", binding.object_prefix);
    let mut writer = BifrostVortexWriter::try_new(Vec::new(), &schema, &path, &[])?;
    writer.write(&batch)?;
    let (_, _, object) = writer.finish(foreign, None)?;
    cluster
        .storage_objects()
        .put(
            &object_store::path::Path::from(path.as_str()),
            object.clone().into(),
        )
        .await?;
    let mut conn = cluster.pg_fixture().tenant_conn_for(owner).await?;
    sqlx::query(
        "INSERT INTO vala.file_list \
         (id,data_tenant_id,namespace,table_name,file_path,file_size,row_count,min_event_time,max_event_time,partition_granularity,partition_start,node_id,file_checksum,writer_epoch,wal_lsn_min,wal_lsn_max,promotion_record) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,'day',$10,$11,$12,1,9001,9001,'{\"fixture\": \"oracle-foreign-tripwire\"}'::jsonb)",
    )
    .bind(uuid::Uuid::now_v7())
    .bind(owner.as_uuid())
    .bind(&binding.logical_namespace)
    .bind(&binding.table_name)
    .bind(&path)
    .bind(i64::try_from(object.len())?)
    .bind(1_i64)
    .bind(Utc::now())
    .bind(Utc::now())
    .bind(chrono::DateTime::<Utc>::UNIX_EPOCH)
    .bind(node_id)
    .bind(hex::encode(Sha256::digest(&object)))
    .execute(&mut **conn.transaction())
    .await?;
    conn.commit().await?;
    Ok(())
}

/// Drain a public query stream and require its terminal row count to match frames.
///
/// # Errors
///
/// Returns client or Arrow errors, and an error when the terminal is missing
/// or its row count differs from the frames received.
pub(crate) async fn query_rows(client: &WyrdClient, table: &str) -> Result<u64, JourneyError> {
    let mut stream = wyrd_client::Bifrost::query_only(client)
        .query(&BifrostQueryRequest {
            params: Vec::new(),
            sql: format!(
                "SELECT id, filter_key, unused_payload FROM bifrost.bifrost.{table} ORDER BY id"
            ),
            deadline_ms: None,
            profile: false,
            row_limit: None,
        })
        .await?;
    let mut rows = 0_u64;
    while let Some(batch) = stream.next_batch().await? {
        rows = rows.saturating_add(u64::try_from(batch.num_rows())?);
    }
    let terminal = stream.terminal().ok_or("query terminal missing")?;
    if terminal.row_count != rows {
        return Err("terminal row count differs from Arrow frames".into());
    }
    Ok(rows)
}
/// Builds one authenticated in-process query context for the fixture tenant.
///
/// The journey drives Oracle in process, so it authenticates the same way the public query service does — a tenant-bound principal
/// holding exactly `bifrost:query:read` — and hands Oracle the identical
/// context its own gRPC surface would have built.
pub(crate) fn query_context(
    tenant: DataTenantId,
) -> Result<vala_bifrost_redux::oracle::AuthorizedQueryContext, JourneyError> {
    let permission = Permission::bifrost_query_read();
    let principal = Principal::new(
        PrincipalId::new(uuid::Uuid::now_v7()),
        PrincipalKind::User,
        tenant,
        PermissionSet::from_iter([permission.clone()]),
    );
    Ok(vala_bifrost_redux::oracle::AuthorizedQueryContext::try_new(
        principal,
        tenant,
        RequestId::now_v7(),
        None,
        AuthMethod::Internal,
        permission,
    )?)
}

/// Returns every Oracle node's live Analytical ownership, leader and follower
/// halves.
///
/// A node that composed no Oracle is skipped rather than refused: a Scribe-only
/// node has no Analytical ownership to inspect, so demanding one from it would
/// report a correct topology as a failure.
///
/// # Errors
///
/// Returns an error when an Oracle node composed no Analytical handle or its
/// ownership lock is poisoned.
pub(crate) fn live_ownership(
    cluster: &WyrdTestCluster,
) -> Result<Vec<AnalyticalLiveInspection>, JourneyError> {
    cluster
        .servers()
        .filter_map(|server| server.state().bifrost_query())
        .map(|query| {
            let engine = query.engine();
            let handle = engine
                .analytical_execution()
                .ok_or("Oracle composed no Analytical handle")?;
            Ok(handle.live()?)
        })
        .collect()
}

/// Waits, under a bound, for every node to retain no Analytical ownership.
///
/// A follower settles on its own stage-operation path rather than with the
/// leader's stream, so the assertion is a bounded convergence rather than an
/// instantaneous read. It is bounded because a node that never converges is a
/// leak, and reporting it as a timeout is the point.
///
/// # Errors
///
/// Returns the first inspection error, or a description of what a node still
/// retained when the bound expired.
pub(crate) async fn await_clean_nodes(cluster: &WyrdTestCluster) -> Result<(), JourneyError> {
    for _ in 0..CLEAN_NODE_POLLS {
        let live = live_ownership(cluster)?;
        if live.iter().all(AnalyticalLiveInspection::is_clean) {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    Err(format!(
        "nodes still retain Analytical ownership: {:?}",
        live_ownership(cluster)?
    )
    .into())
}

/// Bound on how long terminal cleanup may take before it is called a leak.
pub(crate) const CLEAN_NODE_POLLS: usize = 50;

/// Left-table rows in the qualified Analytical baseline workload.
///
/// Wider than the right table so the join is not an identity.
pub(crate) const ANALYTICAL_LEFT_ROWS: i64 = 400_000;

/// Right-table rows in the qualified Analytical baseline workload.
///
/// The join key range that actually matches, and therefore the result's row
/// count.
pub(crate) const ANALYTICAL_RIGHT_ROWS: i64 = 300_000;

/// Digits the baseline query left-pads each id to.
pub(crate) const ANALYTICAL_KEY_DIGITS: usize = 6;

/// Builds the qualified Analytical baseline statement over two fixture tables.
///
/// One equi-join, one fixed-width grouped aggregate, and one output sort over
/// the zero-padded id, so string order equals numeric order.
pub(crate) fn analytical_baseline_sql(left: &str, right: &str) -> String {
    format!(
        "SELECT LPAD(CAST(l.id AS VARCHAR), {ANALYTICAL_KEY_DIGITS}, '0') AS filter_key, COUNT(*) AS matched          FROM bifrost.bifrost.{left} AS l          JOIN bifrost.bifrost.{right} AS r ON l.id = r.id          GROUP BY l.id ORDER BY filter_key"
    )
}

/// Recomputes the exact result [`analytical_baseline_sql`] must produce.
///
/// Generated from the fixture's own definition rather than from anything the
/// cluster returned, so a query that silently dropped, duplicated, or reordered
/// rows cannot agree with it.
pub(crate) fn expected_analytical_digest() -> String {
    let mut digest = Sha256::new();
    for id in 0..ANALYTICAL_RIGHT_ROWS {
        let key = format!("{id:0ANALYTICAL_KEY_DIGITS$}");
        digest.update(u32::try_from(key.len()).unwrap_or(u32::MAX).to_le_bytes());
        digest.update(key.as_bytes());
        digest.update(1_i64.to_le_bytes());
    }
    format!("{:x}", digest.finalize())
}

/// Return a collision-free SQL identifier for one serialized journey.
pub(crate) fn unique_table(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::now_v7().simple())
}

/// Number of hex characters in one row's `unused_payload` value.
///
/// Large enough that the column is a real fraction of a published file rather
/// than a rounding error, and small enough that a journey writing dozens of
/// single-row batches through the public ingest path stays quick.
const UNUSED_PAYLOAD_CHARS: usize = 4096;

/// Builds one row's deterministic, high-entropy `unused_payload` value.
///
/// The value is derived from `id` alone, so a fixture is reproducible across
/// runs and across nodes, and it is generated by a splitmix64 sequence rather
/// than a repeated literal so the file's dictionary and compression encodings
/// cannot collapse it to near-zero bytes. A payload that compressed away would
/// make a projection proof measure nothing.
pub(crate) fn unused_payload(id: i64) -> String {
    use std::fmt::Write as _;
    let mut state = 0x9E37_79B9_7F4A_7C15_u64
        .wrapping_mul(id.cast_unsigned())
        .wrapping_add(1);
    let mut out = String::with_capacity(UNUSED_PAYLOAD_CHARS);
    while out.len() < UNUSED_PAYLOAD_CHARS {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let _ = write!(out, "{z:016x}");
    }
    out.truncate(UNUSED_PAYLOAD_CHARS);
    out
}

/// Bound on how long the fixture drives Forge planning passes before it gives
/// up on compacting its first batch.
///
/// A wall clock rather than a count of passes. The loop waits on the worker
/// completion observer, and that observer reports every completion the node
/// makes — including one for a second tenant's table in the same fixture. A
/// counted budget let those unrelated completions spend all of it in a few
/// seconds, before this table's own demand was schedulable, so the journey
/// failed with nothing compacted and no time elapsed. Generous, because a pass
/// may claim nothing, retry, or lose a lease race; finite, because a stalled
/// Forge must fail the journey rather than hang it.
pub(crate) const COMPACTION_BUDGET: Duration = Duration::from_mins(3);

/// Longest one requested pass is waited on before the loop re-reads the truth.
pub(crate) const COMPACTION_PASS_WAIT: Duration = Duration::from_secs(30);

/// Floor on one loop iteration, so a fixture whose completions return instantly
/// polls Postgres and nudges the scheduler at a bounded rate instead of
/// spinning on them for the whole budget.
const COMPACTION_POLL_FLOOR: Duration = Duration::from_millis(100);

/// Waits until Forge has promoted every sealed file already written for
/// `table`, so that a later query reads them through the Iceberg snapshot
/// rather than the hot manifest.
///
/// "Compacted" here is the durable `vala.file_list.compacted` flag, which
/// promotion settlement sets when a hot object is fast-appended unchanged into
/// an Iceberg snapshot. No rewrite is involved: promotion has no partition or
/// age gate, and Forge already promotes each object on the Scribe publication
/// hint, often before this helper runs. The helper only drives and observes
/// that route until it has finished for `expected` inputs:
///
/// * Every node's Forge clock is advanced one day first. Promotion does not
///   read it, but every time-based Forge decision does — the compaction
///   interval's due rule and snapshot-expiration age among them — so a caller
///   that measures files exactly as Scribe sealed them disables compaction on
///   its table.
/// * Each iteration requests one production scheduler pass. The leader also
///   sweeps promotion debt on its own 10-second heartbeat, but a requested
///   pass retries a promotion that was deferred behind the table's active
///   attempt without waiting for that tick. The wait is on the worker
///   completion observer, which reports inline coordinator promotions and
///   claimed attempts alike.
/// * A promotion that lands in `retryable` has to become eligible again. Real
///   backoff is a minute or more; `release_forge_retries` moves the durable
///   `next_eligible_at` back instead of sleeping, leaving the attempt count
///   and failure classification untouched.
///
/// A caller holding a promotion commit parked at the commit seam must release
/// it first; while it is parked every promotion of the table defers behind it
/// and this helper exhausts its budget.
///
/// The loop is bounded by [`COMPACTION_BUDGET`] and its exit condition is the
/// durable `compacted` flag, not a pass or completion count: a pass that
/// promoted nothing, and a completion for some other table, must not be
/// mistaken for this batch having moved tiers — nor, since the budget is a wall
/// clock, allowed to consume the time this batch is waiting for.
///
/// # Errors
///
/// Returns an error when the observer is absent, when the clock cannot be
/// advanced, when a Postgres probe fails, or when fewer than `expected` inputs
/// are compacted before [`COMPACTION_BUDGET`] elapses.
pub(crate) async fn compact_sealed_batch(
    cluster: &WyrdTestCluster,
    tenant: wyrd_spec::DataTenantId,
    table: &str,
    expected: i64,
) -> Result<(), JourneyError> {
    let observer = cluster
        .forge_completion_observer()
        .ok_or("cluster was started without a Forge completion observer")?;
    for server in cluster.servers() {
        server
            .forge_clock()
            .advance(chrono::Duration::days(1))
            .map_err(|error| format!("close the written partition: {error}"))?;
    }
    let deadline = std::time::Instant::now() + COMPACTION_BUDGET;
    loop {
        let (compacted, hot) = file_tier_counts(cluster, tenant, table).await?;
        if compacted >= expected {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "Forge compacted {compacted} of {expected} sealed inputs within \
                 {COMPACTION_BUDGET:?} ({hot} still hot)"
            )
            .into());
        }
        release_forge_retries(cluster, tenant, table).await?;
        let target = observer.completed().saturating_add(1);
        cluster.request_forge_scheduler_pass_for_test();
        // A lapsed wait is not a failure on its own: the pass may legitimately
        // have found nothing to claim on this iteration. The durable flag
        // checked at the top of the next iteration is the real verdict.
        let _ =
            tokio::time::timeout(COMPACTION_PASS_WAIT, observer.wait_for_at_least(target)).await;
        tokio::time::sleep(COMPACTION_POLL_FLOOR).await;
    }
}
/// Path segment every Forge rewrite output carries beneath its table root.
pub(crate) const FORGE_DATA_SEGMENT: &str = "/data/forge/";

/// Advances every Forge clock past the compaction interval and waits,
/// bounded, until each of `tables`' current snapshots plans only Forge
/// outputs.
///
/// Each iteration releases retry backoff, requests a scheduler pass, and
/// waits for a worker completion; the exit condition is the planned data
/// files themselves, never a pass or completion count.
///
/// # Errors
///
/// Returns clock, catalog, scan-planning, or Postgres errors, or an error
/// naming the tables still planning Scribe objects when
/// [`COMPACTION_BUDGET`] elapses.
pub(crate) async fn await_rewrite(
    cluster: &WyrdTestCluster,
    server: &wyrd_testing::WyrdTestServer,
    tables: &[(BifrostNamespace, &str)],
) -> Result<(), JourneyError> {
    let observer = cluster
        .forge_completion_observer()
        .ok_or("cluster was started without a Forge completion observer")?;
    for node in cluster.servers() {
        node.forge_clock()
            .advance(chrono::Duration::days(1))
            .map_err(|error| format!("elapse the compaction interval: {error}"))?;
    }
    let tenant = cluster.data_tenant_id();
    let deadline = std::time::Instant::now() + COMPACTION_BUDGET;
    loop {
        let mut pending = Vec::new();
        for &(namespace, table) in tables {
            let paths = planned_paths(server, tenant, namespace, table).await?;
            if paths.is_empty() || !paths.iter().all(|path| path.contains(FORGE_DATA_SEGMENT)) {
                pending.push(format!("{table}: {paths:?}"));
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("the rewrite did not publish: {pending:?}").into());
        }
        for &(_, table) in tables {
            release_forge_retries(cluster, tenant, table).await?;
        }
        let target = observer.completed().saturating_add(1);
        cluster.request_forge_scheduler_pass_for_test();
        // A lapsed wait is not a verdict: the planned files checked at the
        // top of the next iteration are.
        let _ =
            tokio::time::timeout(COMPACTION_PASS_WAIT, observer.wait_for_at_least(target)).await;
    }
}

/// The data-file paths one table's current Iceberg snapshot plans.
///
/// # Errors
///
/// Returns catalog, binding, or scan-planning errors.
pub(crate) async fn planned_paths(
    server: &wyrd_testing::WyrdTestServer,
    tenant: DataTenantId,
    namespace: BifrostNamespace,
    table: &str,
) -> Result<Vec<String>, JourneyError> {
    planned_paths_filtered(server, tenant, namespace, table, None).await
}

/// The data-file paths one table's current Iceberg snapshot plans under an
/// optional Iceberg manifest filter.
///
/// # Errors
///
/// Returns catalog, binding, or scan-planning errors.
pub(crate) async fn planned_paths_filtered(
    server: &wyrd_testing::WyrdTestServer,
    tenant: DataTenantId,
    namespace: BifrostNamespace,
    table: &str,
    filter: Option<iceberg::expr::Predicate>,
) -> Result<Vec<String>, JourneyError> {
    let catalog = server
        .state()
        .bifrost_catalog()
        .ok_or("Scribe composition retains the shared catalog")?
        .iceberg_catalog();
    let binding = TenantTableBinding::resolve((tenant, TableRef::new(namespace, table)))?;
    let loaded = catalog.load_table(&binding.table_ident()).await?;
    if loaded.metadata().current_snapshot().is_none() {
        return Ok(Vec::new());
    }
    let mut builder = loaded.scan().select_all();
    if let Some(predicate) = filter {
        builder = builder.with_filter(predicate);
    }
    let mut tasks = builder.build()?.plan_files().await?;
    let mut paths = Vec::new();
    while let Some(task) = futures_util::TryStreamExt::try_next(&mut tasks).await? {
        paths.push(task.data_file_path);
    }
    Ok(paths)
}

/// Commits one table property through the shared catalog, outside Forge.
///
/// # Errors
///
/// Returns the catalog load, transaction, or commit error.
pub(crate) async fn set_table_property(
    catalog: &Arc<dyn iceberg::Catalog>,
    binding: &TenantTableBinding,
    key: &str,
    value: &str,
) -> Result<(), JourneyError> {
    let loaded = catalog.load_table(&binding.table_ident()).await?;
    let tx = iceberg::transaction::Transaction::new(&loaded);
    let tx = iceberg::transaction::ApplyTransactionAction::apply(
        tx.update_table_properties()
            .set(key.to_owned(), value.to_owned()),
        tx,
    )?;
    tx.commit_once(catalog.as_ref()).await?;
    Ok(())
}

/// Makes every `retryable` Forge task for one table immediately eligible.
///
/// Backoff between attempts is real production time, which a bounded journey
/// cannot wait out. Only `next_eligible_at` and `ready_at` move; the attempt
/// count and failure classification are left alone, so a task that is failing
/// for a real reason still exhausts its attempts and still reports why.
///
/// # Errors
///
/// Returns the SQLx error when the eligibility update cannot be applied.
pub(crate) async fn release_forge_retries(
    cluster: &WyrdTestCluster,
    tenant: wyrd_spec::DataTenantId,
    table: &str,
) -> Result<(), JourneyError> {
    sqlx::query(
        "UPDATE vala.forge_tasks \
         SET ready_at = statement_timestamp(), \
             next_eligible_at = statement_timestamp() - interval '15 minutes' \
         WHERE data_tenant_id = $1 AND table_name = $2 AND state = 'retryable'",
    )
    .bind(tenant.as_uuid())
    .bind(table)
    .execute(cluster.pg_fixture().operator_pool().pool())
    .await?;
    Ok(())
}

/// Returns `(compacted, hot)` durable file counts for one tenant-owned table.
///
/// Reads `vala.file_list` through the operator pool because the split between
/// the two tiers is durable server state the journey has no client-visible
/// projection of; the query's own metrics report scan totals without naming
/// which leaf produced them.
///
/// # Errors
///
/// Returns the SQLx error when either count cannot be read.
pub(crate) async fn file_tier_counts(
    cluster: &WyrdTestCluster,
    tenant: wyrd_spec::DataTenantId,
    table: &str,
) -> Result<(i64, i64), JourneyError> {
    let pool = cluster.pg_fixture().operator_pool().pool();
    let compacted: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM vala.file_list WHERE data_tenant_id = $1 AND table_name = $2 AND compacted",
    )
    .bind(tenant.as_uuid())
    .bind(table)
    .fetch_one(pool)
    .await?;
    let hot: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM vala.file_list WHERE data_tenant_id = $1 AND table_name = $2 AND NOT compacted",
    )
    .bind(tenant.as_uuid())
    .bind(table)
    .fetch_one(pool)
    .await?;
    Ok((compacted, hot))
}

/// Bounded polls the journey waits for a pod to return to its baseline.
pub(crate) const BASELINE_POLLS: usize = 50;

/// Waits, bounded, until one pod's ownership returns to its recorded baseline.
///
/// # Errors
///
/// Returns the ownership read failure, or a description of what the pod still
/// retained when the bound expired.
pub(crate) async fn await_baseline(
    cluster: &crate::peer_cluster::PeerCluster,
    index: usize,
    before: crate::peer_cluster::OracleOwnershipSnapshot,
) -> Result<(), JourneyError> {
    for _ in 0..BASELINE_POLLS {
        if cluster.ownership_snapshot(index)? == before {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let after = cluster.ownership_snapshot(index)?;
    Err(format!("pod {index} did not return to {before:?}, holds {after:?}").into())
}

/// Runs one public query to its terminal and renders every cell as text.
///
/// Rendering through Arrow's display formatter lets one comparison cover
/// strings, integers, and booleans without a per-column downcast.
///
/// # Errors
///
/// Returns the SDK error unchanged so a caller can read its catalog code, or a
/// message when the stream ends without a terminal or a cell cannot render.
pub(crate) async fn run_rows(
    client: &WyrdClient,
    sql: &str,
) -> Result<(wyrd_spec::vala::api::QueryClass, Vec<Vec<String>>), JourneyError> {
    let mut stream = wyrd_client::Bifrost::query_only(client)
        .query(&BifrostQueryRequest {
            sql: sql.to_owned(),
            deadline_ms: Some(30_000),
            params: Vec::new(),
            profile: false,
            row_limit: None,
        })
        .await?;
    let mut rows = Vec::new();
    while let Some(batch) = stream.next_batch().await? {
        rows.extend(render_rows(&batch)?);
    }
    let terminal = stream
        .terminal()
        .ok_or("public query produced no terminal frame")?;
    Ok((terminal.query_class, rows))
}

/// Renders every cell of one batch with Arrow's display formatter.
///
/// # Errors
///
/// Returns the formatter error for a column it cannot render.
pub(crate) fn render_rows(batch: &RecordBatch) -> Result<Vec<Vec<String>>, JourneyError> {
    (0..batch.num_rows())
        .map(|row| {
            batch
                .columns()
                .iter()
                .map(|column| Ok(arrow::util::display::array_value_to_string(column, row)?))
                .collect()
        })
        .collect()
}

/// Bound on how long one awaited observation may take before it is a failure.
pub(crate) const OBSERVATION_DEADLINE: Duration = Duration::from_mins(1);

/// Interval between polls for a settled gauge.
pub(crate) const PHYSICAL_EVIDENCE_INTERVAL: Duration = Duration::from_millis(100);

/// Polls the Oracle's own runtime inspection until `ready` holds.
///
/// # Errors
///
/// Returns the inspection error, or a timeout naming the last inspection.
pub(crate) async fn wait_inspection(
    server: &wyrd_testing::server::WyrdTestServer,
    ready: impl Fn(&wyrd_testing::server::OracleRuntimeInspection) -> bool,
) -> Result<(), JourneyError> {
    let deadline = tokio::time::Instant::now() + OBSERVATION_DEADLINE;
    loop {
        let inspection = server.oracle_runtime_inspection()?;
        if ready(&inspection) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(
                format!("the Oracle never reached the awaited state: {inspection:?}").into(),
            );
        }
        tokio::time::sleep(PHYSICAL_EVIDENCE_INTERVAL).await;
    }
}
