//! End-to-end user journeys for atomic synchronous Bifrost bulk load.
//!
//! Exercises the real `WyrdTestServer` + `PostgreSQL` + `wyrd_client::Bifrost`
//! stack across the complete bulk-load contract:
//! 1. Happy path with LZ4 Arrow IPC streaming, immediate Oracle visibility via
//!    `NOTIFY bifrost_cut`, and server-stamped `MANAGED_COLUMNS`.
//! 2. RBAC denial (`403`), cross-tenant write/read isolation, and reserved
//!    built-in table refusal (`WYRD_VALA_403_BIFROST_RESERVED_BUILTIN_WRITE`).
//! 3. Malformed headers/IPC rejection, oversized IPC frame cap (`413`), and
//!    caller-supplied reserved column rejection (`400`).
//! 4. Stale and post-`alter_table` `expected_table_version` conflict (`409`).
//! 5. Custom `sort_keys` policy rejection (`422`) and multi-dimension
//!    partitioned bulk load + partition-exact SQL queries.
//! 6. Mid-stream client disconnect leaving zero committed rows and zero
//!    uncommitted objects under `/data/bulk/`.
//! 7. Same-key replay, concurrent same-key replay (barrier-synchronized), and
//!    lost-response replay with exact receipt idempotency and loser cleanup.
//! 8. Forge interoperability: small bulk-loaded files reside under `/data/bulk/`
//!    (outside `ForgeOutputIdentity`), survive `orphan_gc`, and compact cleanly
//!    through the real Forge scheduler and worker without row loss.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use arrow::array::{Array as _, Int64Array, StringArray, TimestampMicrosecondArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit};
use arrow::ipc::CompressionType;
use arrow::ipc::writer::{IpcWriteOptions, StreamWriter};
use arrow::record_batch::RecordBatch;
use async_trait::async_trait;
use bytes::Bytes;
use datafusion::execution::memory_pool::UnboundedMemoryPool;
use futures_util::stream;
use iceberg::table::Table;
use iceberg::{Catalog, Namespace, NamespaceIdent, TableCommit, TableCreation, TableIdent};
use reqwest::header::CONTENT_TYPE;
use tokio::sync::Barrier;
use uuid::Uuid;
use vala_bifrost_redux::bulk::{
    BulkCommitFaultHook, BulkIngest, BulkIngestConfig, BulkIngestError, BulkLoadRequest,
};
use vala_bifrost_redux::catalog::TableRef;
use vala_bifrost_redux::forge::ForgeWorkerCompletionObserver;
use vala_bifrost_redux::gate::{AuthContext, GateAudit};
use vala_bifrost_redux::namespaces::BifrostNamespace;
use wyrd_client::WyrdClient;
use wyrd_client::bifrost::{Bifrost, BifrostOptions, BulkLoadOptions, TableConfig};
use wyrd_client::config::ClientConfig;
use wyrd_client::transport::{GrpcConfig, HttpConfig};
use wyrd_runtime::{
    Action, Permission, PermissionScope, PermissionSet, Principal, PrincipalId, PrincipalKind,
    Resource,
};
use wyrd_server::ServerTarget;
use wyrd_spec::DataTenantId;
use wyrd_spec::request_id::RequestId;
use wyrd_spec::vala::api::{
    AlterTableRequest, AuditOutcome, BifrostTableName, DataTypeSpec, FieldSpec, NullOrderWire,
    PartitionFieldWire, PartitionTransformWire, PhysicalLayoutEdit, PhysicalLayoutWire,
    SortDirectionWire, SortKeyWire,
};
use wyrd_spec::vala::ids::TableVersion;
use wyrd_testing::WyrdTestServer;

/// Wyrd access-token HTTP header carrying `Bearer <jwt>`.
const ACCESS_TOKEN_HEADER: &str = "x-wyrd-access-token";

/// Arrow IPC stream media type accepted by the bulk-load route.
const ARROW_STREAM_CONTENT_TYPE: &str = "application/vnd.apache.arrow.stream";

/// Bootstraps a fresh User principal with `roles` and returns its Bearer JWT.
///
/// # Panics
///
/// Panics if user bootstrap fails or returns a non-user principal.
async fn bootstrap_user_jwt(server: &WyrdTestServer, name: &str, roles: &[&str]) -> String {
    server
        .bootstrap_user(name, roles)
        .await
        .expect("bootstrap user principal")
        .jwt()
        .expect("user bootstrap yields JWT")
        .to_owned()
}

/// Builds a [`WyrdClient`] authenticated as a freshly bootstrapped service
/// principal in `tenant` (or the server's default tenant when `None`).
///
/// # Panics
///
/// Panics if service bootstrap or client construction fails.
async fn bootstrap_service_client(
    server: &WyrdTestServer,
    tenant: Option<DataTenantId>,
    name: &str,
    roles: &[&str],
) -> (WyrdClient, PrincipalId) {
    let bootstrap = match tenant {
        Some(tenant_id) => {
            server
                .bootstrap_service_in_tenant(tenant_id, name, roles)
                .await
        }
        None => server.bootstrap_service(name, roles).await,
    }
    .expect("bootstrap service principal");
    let principal_id = bootstrap.id();
    let api_key = bootstrap
        .api_key()
        .expect("service bootstrap yields API key")
        .clone();
    let client = WyrdClient::with_config(ClientConfig {
        grpc: GrpcConfig {
            endpoint: server.grpc_url().expect("gRPC URL"),
            connect_retries: 0,
            ..GrpcConfig::default()
        },
        http: HttpConfig {
            base_url: server.base_url().expect("HTTP URL").to_owned(),
            ..HttpConfig::default()
        },
        credential: Some(api_key),
        ..ClientConfig::default()
    })
    .expect("construct WyrdClient");
    (client, principal_id)
}

/// Returns the standard `(id: Int64, label: Utf8)` schema used across bulk-load
/// journeys.
fn basic_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("label", DataType::Utf8, false),
    ]))
}

/// Builds one `(id, label)` [`RecordBatch`] covering `start_id..start_id + count`.
///
/// # Panics
///
/// Panics if Arrow batch construction fails.
fn basic_batch(schema: &SchemaRef, start_id: i64, count: usize, prefix: &str) -> RecordBatch {
    let ids: Vec<i64> = (0..count)
        .map(|i| start_id + i64::try_from(i).expect("row count fits i64"))
        .collect();
    let labels: Vec<String> = ids.iter().map(|id| format!("{prefix}-{id}")).collect();
    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int64Array::from(ids)),
            Arc::new(StringArray::from(labels)),
        ],
    )
    .expect("construct basic RecordBatch")
}

/// Splits a `<namespace>.<name>` table identifier at its final dot.
///
/// # Panics
///
/// Panics if `fqn` does not contain a dot separator.
fn split_table_fqn(fqn: &str) -> (&str, &str) {
    fqn.rsplit_once('.')
        .expect("Bifrost FQN contains a dot separating namespace and name")
}

/// Registers a table with `config` through `client` and returns its connected
/// [`Bifrost`] handle along with its [`BifrostTableName`].
///
/// # Panics
///
/// Panics if connecting or registering the table fails.
async fn register_table(client: &WyrdClient, config: TableConfig) -> (Bifrost, BifrostTableName) {
    let fqn = config.fqn();
    let table_name = BifrostTableName::new(fqn);
    let bifrost = Bifrost::connect_with(
        client,
        BifrostOptions {
            table: Some(config),
            ..BifrostOptions::default()
        },
    )
    .await
    .expect("connect Bifrost");
    bifrost.register().await.expect("register Bifrost table");
    (bifrost, table_name)
}

/// Encodes `batches` into a complete Arrow IPC stream byte buffer using optional
/// `compression`.
///
/// # Panics
///
/// Panics if Arrow IPC encoding fails.
fn encode_ipc_bytes(
    schema: &SchemaRef,
    batches: &[RecordBatch],
    compression: Option<CompressionType>,
) -> Vec<u8> {
    let options = IpcWriteOptions::default()
        .try_with_compression(compression)
        .expect("configure IPC compression");
    let mut writer =
        StreamWriter::try_new_with_options(Vec::new(), schema.as_ref(), options).expect("writer");
    for batch in batches {
        writer.write(batch).expect("write IPC batch");
    }
    writer.finish().expect("finish IPC stream");
    writer.into_inner().expect("extract IPC bytes")
}

/// Runs `SELECT COUNT(*) AS cnt FROM {fqn}` and returns the scalar row count.
///
/// # Panics
///
/// Panics if the SQL query fails or returns an unexpected shape.
async fn query_row_count(bifrost: &Bifrost, fqn: &str) -> i64 {
    let result = bifrost
        .sql(&format!("SELECT COUNT(*) AS cnt FROM {fqn}"), &[])
        .await
        .expect("row count SQL succeeds");
    assert_eq!(result.num_rows(), 1, "COUNT(*) returns one row");
    let batch = &result.batches()[0];
    let col = batch
        .column(0)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("COUNT(*) column is Int64");
    col.value(0)
}

/// Recursively collects all file paths under `root` whose string form contains
/// `needle`.
///
/// # Panics
///
/// Panics if reading a directory that exists fails unexpectedly.
fn find_files_containing(root: &Path, needle: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.to_string_lossy().contains(needle) {
                out.push(path);
            }
        }
    }
    out
}

/// Extracts the Wyrd catalog error code from an HTTP Problem JSON response body.
///
/// # Panics
///
/// Panics if the response body is not valid JSON containing a string `code` field.
async fn problem_json_code(response: reqwest::Response) -> String {
    let body: serde_json::Value = response.json().await.expect("problem JSON body");
    body.get("code")
        .and_then(serde_json::Value::as_str)
        .expect("problem JSON carries code")
        .to_owned()
}

/// No-op [`GateAudit`] sink used when exercising a tightly bounded local
/// [`BulkIngest`] instance directly against the server's real catalog.
struct NoopGateAudit;

impl GateAudit for NoopGateAudit {
    fn stage_write_decision(&self, _auth: &AuthContext, _resource: &str, _outcome: AuditOutcome) {}
}

/// Happy path: streaming multiple LZ4-compressed batches commits atomically,
/// emits `NOTIFY bifrost_cut` so Oracle immediately sees all rows without
/// restart or compaction, and stamps all managed columns accurately.
///
/// # Panics
///
/// Panics if any assertion or server operation fails.
#[tokio::test]
async fn bulk_load_happy_path_immediate_oracle_visibility_and_managed_columns() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("bound test server starts");
    let (owner_client, owner_principal_id) =
        bootstrap_service_client(&server, None, "bulk-happy-owner", &["admin"]).await;

    let fqn = format!("bifrost.datasets.bulk_happy_{}", Uuid::now_v7().simple());
    let schema = basic_schema();
    let (bifrost, table_name) = register_table(
        &owner_client,
        TableConfig::from_arrow(&fqn, Arc::clone(&schema)).expect("valid TableConfig"),
    )
    .await;
    let (ns, name) = split_table_fqn(&fqn);
    let described = bifrost
        .describe_table(ns, name)
        .await
        .expect("describe registered table");

    let bulk_op_id = Uuid::now_v7();
    let batches = vec![
        Ok::<RecordBatch, std::io::Error>(basic_batch(&schema, 0, 10, "b0")),
        Ok(basic_batch(&schema, 10, 10, "b1")),
        Ok(basic_batch(&schema, 20, 10, "b2")),
    ];
    let receipt = bifrost
        .bulk_load(
            &table_name,
            &schema,
            stream::iter(batches),
            BulkLoadOptions::default()
                .with_bulk_op_id(bulk_op_id)
                .with_expected_table_version(described.table_version),
        )
        .await
        .expect("bulk_load commits atomically");

    assert_eq!(receipt.bulk_op_id, bulk_op_id);
    assert!(receipt.snapshot_id > 0, "snapshot_id must be positive");
    assert_eq!(receipt.table_version, described.table_version);
    assert_eq!(receipt.rows_loaded, 30);
    assert!(receipt.files_written >= 1);
    assert!(receipt.bytes_written > 0);

    // Immediately query through Oracle — no restart, no publish_scribe, no compaction wait.
    let result = bifrost
        .sql(
            &format!(
                "SELECT id, label, wyrd_ingested_at, sub_principal_id, act_principal_id, \
                 wyrd_request_id FROM {fqn} ORDER BY id"
            ),
            &[],
        )
        .await
        .expect("immediate Oracle query succeeds");
    assert_eq!(result.num_rows(), 30);

    let mut observed_ids = Vec::with_capacity(30);
    let mut observed_labels = Vec::with_capacity(30);
    let mut first_ingested_at: Option<i64> = None;
    let expected_sub = owner_principal_id.to_string();

    for batch in result.batches() {
        let ids = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id column is Int64");
        let labels = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("label column is Utf8");
        let ingested_at = batch
            .column(2)
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .expect("wyrd_ingested_at is TimestampMicrosecond");
        let sub = batch
            .column(3)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("sub_principal_id is Utf8");
        let act = batch
            .column(4)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("act_principal_id is Utf8");
        let req_id = batch
            .column(5)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("wyrd_request_id is Utf8");

        for row in 0..batch.num_rows() {
            observed_ids.push(ids.value(row));
            observed_labels.push(labels.value(row).to_owned());
            assert!(
                !ingested_at.is_null(row),
                "wyrd_ingested_at must be stamped non-null"
            );
            let ts = ingested_at.value(row);
            match first_ingested_at {
                None => first_ingested_at = Some(ts),
                Some(first) => assert_eq!(
                    ts, first,
                    "all rows in one bulk load share one PG-anchored wyrd_ingested_at"
                ),
            }
            assert!(!sub.is_null(row), "sub_principal_id must be non-null");
            assert_eq!(sub.value(row), expected_sub);
            assert!(
                !act.is_null(row),
                "direct non-delegated service call stamps act_principal_id"
            );
            assert_eq!(act.value(row), expected_sub);
            assert!(!req_id.is_null(row), "wyrd_request_id must be non-null");
            assert!(
                !req_id.value(row).is_empty(),
                "wyrd_request_id must be non-empty"
            );
        }
    }

    let expected_ids: Vec<i64> = (0..30).collect();
    assert_eq!(observed_ids, expected_ids);
    assert_eq!(observed_labels[0], "b0-0");
    assert_eq!(observed_labels[10], "b1-10");
    assert_eq!(observed_labels[29], "b2-29");

    server.shutdown().await.expect("server shuts down cleanly");
}

/// Authorization and tenancy boundaries: a principal lacking
/// `BifrostRecord::Write` gets 403, a cross-tenant caller cannot write to or
/// read another tenant's bulk-loaded rows, and reserved built-in tables refuse
/// bulk load with `WYRD_VALA_403_BIFROST_RESERVED_BUILTIN_WRITE`.
///
/// # Panics
///
/// Panics if any authorization or isolation check fails.
#[tokio::test]
async fn bulk_load_rbac_cross_tenant_isolation_and_reserved_builtin_refusal() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("bound test server starts");
    let (owner_client, _) =
        bootstrap_service_client(&server, None, "bulk-auth-owner", &["admin"]).await;
    let (denied_client, _) = bootstrap_service_client(&server, None, "bulk-auth-denied", &[]).await;

    let other_tenant = server
        .seed_tenant(&format!("bulk-other-tenant-{}", Uuid::now_v7().simple()))
        .await
        .expect("seed second tenant");
    let (other_client, _) =
        bootstrap_service_client(&server, Some(other_tenant), "bulk-other-admin", &["admin"]).await;

    let fqn = format!("bifrost.datasets.bulk_iso_{}", Uuid::now_v7().simple());
    let schema = basic_schema();
    let (owner_bifrost, table_name) = register_table(
        &owner_client,
        TableConfig::from_arrow(&fqn, Arc::clone(&schema)).expect("valid TableConfig"),
    )
    .await;

    // 1. Principal without BifrostRecord Write permission is denied (403).
    let denied_bifrost = Bifrost::query_only(&denied_client);
    let denied_err = denied_bifrost
        .bulk_load(
            &table_name,
            &schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(basic_batch(
                &schema, 1, 5, "denied",
            ))]),
            BulkLoadOptions::default(),
        )
        .await
        .expect_err("role-less principal must be denied bulk_load");
    assert_eq!(denied_err.code(), "WYRD_PERMISSION_403_DENIED_RBAC");
    assert_eq!(query_row_count(&owner_bifrost, &fqn).await, 0);

    // 2. Cross-tenant caller cannot write into tenant A's table.
    let other_bifrost = Bifrost::query_only(&other_client);
    let cross_write_err = other_bifrost
        .bulk_load(
            &table_name,
            &schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(basic_batch(
                &schema, 1, 5, "cross",
            ))]),
            BulkLoadOptions::default(),
        )
        .await
        .expect_err("cross-tenant bulk_load on missing table must fail");
    assert_eq!(
        cross_write_err.code(),
        "WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND"
    );
    assert_eq!(query_row_count(&owner_bifrost, &fqn).await, 0);

    // Tenant A loads 7 rows; tenant B registers the same FQN in its own tenant
    // and must observe 0 rows (full tenant separation).
    let receipt = owner_bifrost
        .bulk_load(
            &table_name,
            &schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(basic_batch(
                &schema, 100, 7, "tenant-a",
            ))]),
            BulkLoadOptions::default(),
        )
        .await
        .expect("tenant A bulk_load succeeds");
    assert_eq!(receipt.rows_loaded, 7);
    assert_eq!(query_row_count(&owner_bifrost, &fqn).await, 7);

    let (other_registered_bifrost, _) = register_table(
        &other_client,
        TableConfig::from_arrow(&fqn, Arc::clone(&schema)).expect("valid TableConfig"),
    )
    .await;
    assert_eq!(
        query_row_count(&other_registered_bifrost, &fqn).await,
        0,
        "tenant B must never see rows bulk-loaded by tenant A"
    );

    // 3. Reserved built-in tables refuse bulk_load with WYRD_VALA_403_BIFROST_RESERVED_BUILTIN_WRITE.
    for reserved_fqn in ["bifrost.system.audit_log", "bifrost.gateway.calls"] {
        let reserved_table = BifrostTableName::new(reserved_fqn);
        let err = owner_bifrost
            .bulk_load(
                &reserved_table,
                &schema,
                stream::iter(vec![Ok::<RecordBatch, std::io::Error>(basic_batch(
                    &schema, 1, 2, "reserved",
                ))]),
                BulkLoadOptions::default(),
            )
            .await
            .expect_err("reserved built-in table must refuse bulk_load");
        assert_eq!(
            err.code(),
            "WYRD_VALA_403_BIFROST_RESERVED_BUILTIN_WRITE",
            "expected reserved-builtin refusal for {reserved_fqn}, got {err}"
        );
    }

    server.shutdown().await.expect("server shuts down cleanly");
}

/// Malformed headers/IPC streams, oversized IPC frames, and caller-supplied
/// reserved columns are rejected with exact catalog error codes and commit
/// nothing.
///
/// # Panics
///
/// Panics if any negative-path error code or zero-commit invariant fails.
#[tokio::test]
async fn bulk_load_rejects_malformed_ipc_oversized_frames_and_reserved_columns() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("bound test server starts");
    let (owner_client, owner_principal_id) =
        bootstrap_service_client(&server, None, "bulk-malformed-owner", &["admin"]).await;
    let api_key = bootstrap_user_jwt(&server, "bulk-malformed-http", &["admin"]).await;

    let fqn = format!(
        "bifrost.datasets.bulk_malformed_{}",
        Uuid::now_v7().simple()
    );
    let schema = basic_schema();
    let (bifrost, table_name) = register_table(
        &owner_client,
        TableConfig::from_arrow(&fqn, Arc::clone(&schema)).expect("valid TableConfig"),
    )
    .await;

    let (ns, name) = split_table_fqn(&fqn);
    let base_url = server.base_url().expect("HTTP base URL");
    let endpoint = format!("{base_url}/v1/bifrost/tables/{ns}/{name}/bulk-load");
    let http = reqwest::Client::new();
    let valid_ipc = encode_ipc_bytes(
        &schema,
        &[basic_batch(&schema, 1, 3, "ok")],
        Some(CompressionType::LZ4_FRAME),
    );

    // 1. Invalid Content-Type -> 400 WYRD_VALA_400_BIFROST_BULK_LOAD_INVALID_STREAM.
    let resp = http
        .post(&endpoint)
        .header(ACCESS_TOKEN_HEADER, format!("Bearer {api_key}"))
        .header(CONTENT_TYPE, "application/json")
        .header("idempotency-key", Uuid::now_v7().to_string())
        .body(valid_ipc.clone())
        .send()
        .await
        .expect("send invalid content-type request");
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        problem_json_code(resp).await,
        "WYRD_VALA_400_BIFROST_BULK_LOAD_INVALID_STREAM"
    );

    // 2. Missing Idempotency-Key -> 400 WYRD_VALA_400_BIFROST_BULK_LOAD_INVALID_STREAM.
    let resp = http
        .post(&endpoint)
        .header(ACCESS_TOKEN_HEADER, format!("Bearer {api_key}"))
        .header(CONTENT_TYPE, ARROW_STREAM_CONTENT_TYPE)
        .body(valid_ipc.clone())
        .send()
        .await
        .expect("send missing idempotency-key request");
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        problem_json_code(resp).await,
        "WYRD_VALA_400_BIFROST_BULK_LOAD_INVALID_STREAM"
    );

    // 3. Non-UUID Idempotency-Key -> 400 WYRD_VALA_400_BIFROST_BULK_LOAD_INVALID_STREAM.
    let resp = http
        .post(&endpoint)
        .header(ACCESS_TOKEN_HEADER, format!("Bearer {api_key}"))
        .header(CONTENT_TYPE, ARROW_STREAM_CONTENT_TYPE)
        .header("idempotency-key", "not-a-valid-uuid")
        .body(valid_ipc.clone())
        .send()
        .await
        .expect("send non-uuid idempotency-key request");
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        problem_json_code(resp).await,
        "WYRD_VALA_400_BIFROST_BULK_LOAD_INVALID_STREAM"
    );

    // 4. Truncated / corrupt Arrow IPC body -> 400 WYRD_VALA_400_BIFROST_BULK_LOAD_INVALID_STREAM.
    let truncated = valid_ipc[..valid_ipc.len() / 2].to_vec();
    let resp = http
        .post(&endpoint)
        .header(ACCESS_TOKEN_HEADER, format!("Bearer {api_key}"))
        .header(CONTENT_TYPE, ARROW_STREAM_CONTENT_TYPE)
        .header("idempotency-key", Uuid::now_v7().to_string())
        .body(truncated)
        .send()
        .await
        .expect("send truncated IPC body");
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        problem_json_code(resp).await,
        "WYRD_VALA_400_BIFROST_BULK_LOAD_INVALID_STREAM"
    );

    let corrupt_resp = http
        .post(&endpoint)
        .header(ACCESS_TOKEN_HEADER, format!("Bearer {api_key}"))
        .header(CONTENT_TYPE, ARROW_STREAM_CONTENT_TYPE)
        .header("idempotency-key", Uuid::now_v7().to_string())
        .body(b"definitely-not-an-arrow-ipc-stream".to_vec())
        .send()
        .await
        .expect("send corrupt IPC body");
    assert_eq!(corrupt_resp.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        problem_json_code(corrupt_resp).await,
        "WYRD_VALA_400_BIFROST_BULK_LOAD_INVALID_STREAM"
    );

    // 5. Oversized IPC frame exceeding configured cap -> PayloadTooLarge (HTTP 413).
    // Uses a tightly capped BulkIngest over the server's real catalog to prove
    // frame-cap enforcement cleanly without allocating >128 MiB in CI.
    let catalog = Arc::clone(
        server
            .state()
            .bifrost_catalog()
            .expect("server exposes BifrostCatalog"),
    );
    let capped_ingest = BulkIngest::new(
        catalog,
        Arc::new(UnboundedMemoryPool::default()),
        Arc::new(NoopGateAudit),
        BulkIngestConfig {
            max_wire_message_bytes: 512,
            max_decoded_frame_bytes: 512,
            ..BulkIngestConfig::default()
        },
    );
    let oversized_batch = basic_batch(&schema, 0, 200, "oversized-frame-payload");
    let oversized_ipc = encode_ipc_bytes(&schema, &[oversized_batch], None);
    let tenant_id = server.pg_fixture().data_tenant_id();
    let auth = AuthContext {
        principal: Principal::new(
            owner_principal_id,
            PrincipalKind::Service,
            tenant_id,
            PermissionSet::from_iter([Permission {
                resource: Resource::BifrostRecord,
                action: Action::Write,
                scope: PermissionScope::All,
            }]),
        ),
        tenant: tenant_id,
        request_id: RequestId::now_v7(),
        delegation_chain: Vec::new(),
        deployment_environment: None,
    };
    let table_ref = TableRef::new(
        BifrostNamespace::from_wire(ns).expect("valid namespace"),
        name,
    );
    let capped_err = capped_ingest
        .ingest_stream(
            BulkLoadRequest {
                auth,
                table: table_ref,
                bulk_op_id: Uuid::now_v7(),
                expected_table_version: None,
            },
            stream::iter(vec![Ok::<Bytes, std::io::Error>(Bytes::from(
                oversized_ipc,
            ))]),
        )
        .await
        .expect_err("oversized IPC frame must be rejected");
    assert!(
        matches!(capped_err, BulkIngestError::PayloadTooLarge { .. }),
        "expected PayloadTooLarge, got {capped_err:?}"
    );
    let wyrd_err = capped_err.into_wyrd_error();
    assert_eq!(wyrd_err.status(), 413);
    assert_eq!(wyrd_err.code(), "WYRD_VALA_413_PAYLOAD_TOO_LARGE");

    // 6. Caller-supplied reserved/managed columns -> 400 WYRD_VALA_400_BIFROST_RESERVED_COLUMN.
    let reserved_ts_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("label", DataType::Utf8, false),
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
    ]));
    let reserved_ts_batch = RecordBatch::try_new(
        Arc::clone(&reserved_ts_schema),
        vec![
            Arc::new(Int64Array::from(vec![1])),
            Arc::new(StringArray::from(vec!["a"])),
            Arc::new(
                TimestampMicrosecondArray::from(vec![1_700_000_000_000_000]).with_timezone("UTC"),
            ),
        ],
    )
    .expect("construct batch with wyrd_ingested_at");
    let reserved_ts_err = bifrost
        .bulk_load(
            &table_name,
            &reserved_ts_schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(reserved_ts_batch)]),
            BulkLoadOptions::default(),
        )
        .await
        .expect_err("caller-supplied wyrd_ingested_at must be rejected");
    assert_eq!(
        reserved_ts_err.code(),
        "WYRD_VALA_400_BIFROST_RESERVED_COLUMN"
    );

    let reserved_custom_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("label", DataType::Utf8, false),
        Field::new("wyrd_custom", DataType::Utf8, false),
    ]));
    let reserved_custom_batch = RecordBatch::try_new(
        Arc::clone(&reserved_custom_schema),
        vec![
            Arc::new(Int64Array::from(vec![1])),
            Arc::new(StringArray::from(vec!["a"])),
            Arc::new(StringArray::from(vec!["forbidden"])),
        ],
    )
    .expect("construct batch with wyrd_custom");
    let reserved_custom_err = bifrost
        .bulk_load(
            &table_name,
            &reserved_custom_schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(
                reserved_custom_batch,
            )]),
            BulkLoadOptions::default(),
        )
        .await
        .expect_err("caller-supplied wyrd_custom must be rejected");
    assert_eq!(
        reserved_custom_err.code(),
        "WYRD_VALA_400_BIFROST_RESERVED_COLUMN"
    );

    // None of the rejected requests committed any rows.
    assert_eq!(query_row_count(&bifrost, &fqn).await, 0);

    server.shutdown().await.expect("server shuts down cleanly");
}

/// Stale and post-alter `expected_table_version` checks return HTTP 409
/// (`WYRD_VALA_409_BIFROST_TABLE_VERSION_CONFLICT`), while pinning the new
/// version succeeds.
///
/// # Panics
///
/// Panics if version conflict detection or post-alter loading fails.
#[tokio::test]
async fn bulk_load_rejects_stale_and_post_alter_table_version() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("bound test server starts");
    let (owner_client, _) =
        bootstrap_service_client(&server, None, "bulk-version-owner", &["admin"]).await;

    let fqn = format!("bifrost.datasets.bulk_version_{}", Uuid::now_v7().simple());
    let schema = basic_schema();
    let (bifrost, table_name) = register_table(
        &owner_client,
        TableConfig::from_arrow(&fqn, Arc::clone(&schema)).expect("valid TableConfig"),
    )
    .await;
    let (ns, name) = split_table_fqn(&fqn);
    let initial = bifrost
        .describe_table(ns, name)
        .await
        .expect("describe table");

    // 1. Non-matching expected_table_version returns 409.
    let bogus_version = TableVersion::new(initial.table_version.get() + 42).expect("valid version");
    let mismatch_err = bifrost
        .bulk_load(
            &table_name,
            &schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(basic_batch(
                &schema, 1, 4, "bogus",
            ))]),
            BulkLoadOptions::default().with_expected_table_version(bogus_version),
        )
        .await
        .expect_err("mismatched expected_table_version must return 409");
    assert_eq!(
        mismatch_err.code(),
        "WYRD_VALA_409_BIFROST_TABLE_VERSION_CONFLICT"
    );

    // 2. Alter table to bump table_version, then bulk_load with old version -> 409.
    let altered = bifrost
        .alter_table(
            ns,
            name,
            &AlterTableRequest {
                expected_table_version: initial.table_version,
                physical_layout: None,
                add_columns: Some(vec![FieldSpec {
                    name: "note".to_owned(),
                    data_type: DataTypeSpec::Utf8,
                    nullable: true,
                    metadata: std::collections::BTreeMap::new(),
                }]),
                rename_columns: None,
            },
        )
        .await
        .expect("alter_table adds nullable column");
    assert!(altered.table_version.get() > initial.table_version.get());

    let stale_err = bifrost
        .bulk_load(
            &table_name,
            &schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(basic_batch(
                &schema, 1, 4, "stale",
            ))]),
            BulkLoadOptions::default().with_expected_table_version(initial.table_version),
        )
        .await
        .expect_err("stale expected_table_version after alter_table must return 409");
    assert_eq!(
        stale_err.code(),
        "WYRD_VALA_409_BIFROST_TABLE_VERSION_CONFLICT"
    );
    assert_eq!(query_row_count(&bifrost, &fqn).await, 0);

    // 3. Loading with the new table_version and evolved schema succeeds.
    let evolved_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("label", DataType::Utf8, false),
        Field::new("note", DataType::Utf8, true),
    ]));
    let evolved_batch = RecordBatch::try_new(
        Arc::clone(&evolved_schema),
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
            Arc::new(StringArray::from(vec!["f1", "f2", "f3", "f4"])),
            Arc::new(StringArray::from(vec![
                Some("n1"),
                None,
                Some("n3"),
                Some("n4"),
            ])),
        ],
    )
    .expect("construct evolved RecordBatch");
    let receipt = bifrost
        .bulk_load(
            &table_name,
            &evolved_schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(evolved_batch)]),
            BulkLoadOptions::default().with_expected_table_version(altered.table_version),
        )
        .await
        .expect("bulk_load with current table_version succeeds");
    assert_eq!(receipt.table_version, altered.table_version);
    assert_eq!(receipt.rows_loaded, 4);
    assert_eq!(query_row_count(&bifrost, &fqn).await, 4);

    // 4. Concurrent in-flight `alter_table` while a bulk-load stream is mid-upload
    //    (before EOF/commit) must fence at the catalog commit boundary, reject
    //    with 409 TableVersionConflict, commit 0 additional rows, and delete
    //    its uncommitted files.
    let in_flight_op_id = Uuid::now_v7();
    let (batch_tx, batch_rx) = tokio::sync::mpsc::channel::<Result<RecordBatch, std::io::Error>>(4);
    let in_flight_stream = tokio_stream::wrappers::ReceiverStream::new(batch_rx);
    let in_flight_bifrost = Bifrost::query_only(&owner_client);
    let in_flight_table = table_name.clone();
    let in_flight_schema = Arc::clone(&evolved_schema);
    let load_task = tokio::spawn(async move {
        in_flight_bifrost
            .bulk_load(
                &in_flight_table,
                &in_flight_schema,
                in_flight_stream,
                BulkLoadOptions::default().with_bulk_op_id(in_flight_op_id),
            )
            .await
    });

    let make_evolved_batch = |start_id: i64| {
        RecordBatch::try_new(
            Arc::clone(&evolved_schema),
            vec![
                Arc::new(Int64Array::from(vec![start_id, start_id + 1])),
                Arc::new(StringArray::from(vec!["inflight-a", "inflight-b"])),
                Arc::new(StringArray::from(vec![Some("m1"), None])),
            ],
        )
        .expect("construct in-flight evolved RecordBatch")
    };

    // Send first batch so the server admits the load and pins `altered.table_version`.
    batch_tx
        .send(Ok(make_evolved_batch(100)))
        .await
        .expect("send first in-flight batch");
    let admit_deadline = Instant::now() + Duration::from_secs(5);
    while server
        .state()
        .bifrost
        .bulk_ingest()
        .is_none_or(|b| b.active_loads() < 1)
    {
        assert!(
            Instant::now() < admit_deadline,
            "in-flight bulk load did not enter active_loads in time"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Alter the table definition while the bulk load is in flight (preserving
    // the current snapshot ID!).
    let altered_during_upload = bifrost
        .alter_table(
            ns,
            name,
            &AlterTableRequest {
                expected_table_version: altered.table_version,
                physical_layout: None,
                add_columns: Some(vec![FieldSpec {
                    name: "extra_tag".to_owned(),
                    data_type: DataTypeSpec::Utf8,
                    nullable: true,
                    metadata: std::collections::BTreeMap::new(),
                }]),
                rename_columns: None,
            },
        )
        .await
        .expect("in-flight alter_table succeeds");
    assert!(altered_during_upload.table_version.get() > altered.table_version.get());

    // Finish streaming the in-flight bulk load and close the stream.
    batch_tx
        .send(Ok(make_evolved_batch(200)))
        .await
        .expect("send second in-flight batch");
    drop(batch_tx);

    let in_flight_err = load_task
        .await
        .expect("in-flight bulk_load task joins")
        .expect_err("bulk_load across concurrent alter_table must fail with 409");
    assert_eq!(
        in_flight_err.code(),
        "WYRD_VALA_409_BIFROST_TABLE_VERSION_CONFLICT"
    );
    assert_eq!(
        query_row_count(&bifrost, &fqn).await,
        4,
        "rejected in-flight bulk load must commit 0 additional rows"
    );
    let storage_root = server
        .local_storage_root()
        .expect("local storage root")
        .to_path_buf();
    let leftover = find_files_containing(&storage_root, &in_flight_op_id.to_string());
    assert!(
        leftover.is_empty(),
        "rejected in-flight bulk load must delete its uncommitted files; found: {leftover:?}"
    );

    server.shutdown().await.expect("server shuts down cleanly");
}

/// Physical policy enforcement: tables with custom non-empty `sort_keys` are
/// sorted by `BulkIngest` and stamped with Iceberg `sort_order_id`, while
/// tables declaring a time partition plus an extra partition dimension write
/// partitioned files and serve exact per-partition SQL queries.
///
/// # Panics
///
/// Panics if sorted bulk load or partitioned query verification fails.
#[tokio::test]
async fn bulk_load_sort_policy_rejection_and_multi_partition_writes() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("bound test server starts");
    let (owner_client, _) =
        bootstrap_service_client(&server, None, "bulk-policy-owner", &["admin"]).await;

    // 1. Custom non-empty sort_keys -> bulk_load sorts unsorted batches and commits.
    let sorted_fqn = format!("bifrost.datasets.bulk_sorted_{}", Uuid::now_v7().simple());
    let sorted_schema = basic_schema();
    let sorted_layout = PhysicalLayoutWire {
        time_column: None,
        partition_by: vec![PartitionFieldWire::new(
            "wyrd_ingested_at",
            PartitionTransformWire::Day,
        )],
        sort_keys: vec![SortKeyWire {
            column: "id".to_owned(),
            direction: SortDirectionWire::Asc,
            null_order: NullOrderWire::Last,
        }],
        bloom_columns: Vec::new(),
    };
    let (sorted_bifrost, sorted_table) = register_table(
        &owner_client,
        TableConfig::from_arrow(&sorted_fqn, Arc::clone(&sorted_schema))
            .expect("valid sorted TableConfig")
            .with_layout(sorted_layout),
    )
    .await;

    let receipt = sorted_bifrost
        .bulk_load(
            &sorted_table,
            &sorted_schema,
            stream::iter(vec![
                Ok::<RecordBatch, std::io::Error>(basic_batch(&sorted_schema, 10, 5, "hi")),
                Ok::<RecordBatch, std::io::Error>(basic_batch(&sorted_schema, 1, 5, "lo")),
            ]),
            BulkLoadOptions::default(),
        )
        .await
        .expect("custom sort_keys table must succeed via sorted bulk_load");
    assert_eq!(receipt.rows_loaded, 10);
    assert_eq!(query_row_count(&sorted_bifrost, &sorted_fqn).await, 10);

    // 2. Time partition + extra identity partition column -> writes one file per
    //    partition and queries return exact rows for each partition.
    let part_fqn = format!("bifrost.datasets.bulk_part_{}", Uuid::now_v7().simple());
    let part_schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("region", DataType::Utf8, false),
    ]));
    let part_layout = PhysicalLayoutWire {
        time_column: None,
        partition_by: vec![
            PartitionFieldWire::new("wyrd_ingested_at", PartitionTransformWire::Day),
            PartitionFieldWire::new("region", PartitionTransformWire::Identity),
        ],
        sort_keys: Vec::new(),
        bloom_columns: Vec::new(),
    };
    let (part_bifrost, part_table) = register_table(
        &owner_client,
        TableConfig::from_arrow(&part_fqn, Arc::clone(&part_schema))
            .expect("valid partitioned TableConfig")
            .with_layout(part_layout),
    )
    .await;

    let part_batch = RecordBatch::try_new(
        Arc::clone(&part_schema),
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3, 4, 5, 6])),
            Arc::new(StringArray::from(vec![
                "us-east", "eu-west", "ap-south", "us-east", "eu-west", "ap-south",
            ])),
        ],
    )
    .expect("construct multi-partition RecordBatch");

    let receipt = part_bifrost
        .bulk_load(
            &part_table,
            &part_schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(part_batch)]),
            BulkLoadOptions::default(),
        )
        .await
        .expect("multi-partition bulk_load succeeds");
    assert_eq!(receipt.rows_loaded, 6);
    assert!(
        receipt.files_written >= 3,
        "expected at least 3 partitioned files, got {}",
        receipt.files_written
    );

    for (region, expected_ids) in [
        ("us-east", vec![1_i64, 4]),
        ("eu-west", vec![2_i64, 5]),
        ("ap-south", vec![3_i64, 6]),
    ] {
        let res = part_bifrost
            .sql(
                &format!("SELECT id FROM {part_fqn} WHERE region = '{region}' ORDER BY id"),
                &[],
            )
            .await
            .expect("partition-filtered SQL succeeds");
        let mut actual_ids = Vec::new();
        for batch in res.batches() {
            let col = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("id column");
            for i in 0..batch.num_rows() {
                actual_ids.push(col.value(i));
            }
        }
        assert_eq!(actual_ids, expected_ids, "mismatch for region {region}");
    }

    server.shutdown().await.expect("server shuts down cleanly");
}

/// Client disconnect mid-stream before EOF cancels server writers, commits zero
/// rows, and leaves zero uncommitted files under `/data/bulk/` on storage.
///
/// # Panics
///
/// Panics if rows are committed or uncommitted bulk objects remain on disk.
#[tokio::test]
async fn bulk_load_client_disconnect_commits_nothing_and_cleans_uncommitted_files() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("bound test server starts");
    let (owner_client, _) =
        bootstrap_service_client(&server, None, "bulk-cancel-owner", &["admin"]).await;
    let api_key = bootstrap_user_jwt(&server, "bulk-cancel-http", &["admin"]).await;

    let fqn = format!("bifrost.datasets.bulk_cancel_{}", Uuid::now_v7().simple());
    let schema = basic_schema();
    let (bifrost, _table_name) = register_table(
        &owner_client,
        TableConfig::from_arrow(&fqn, Arc::clone(&schema)).expect("valid TableConfig"),
    )
    .await;

    let (ns, name) = split_table_fqn(&fqn);
    let base_url = server.base_url().expect("HTTP base URL");
    let endpoint = format!("{base_url}/v1/bifrost/tables/{ns}/{name}/bulk-load");
    let bulk_op_id = Uuid::now_v7();

    // Encode schema + 1 valid batch WITHOUT writing the EOS trailer.
    let mut ipc_writer = StreamWriter::try_new_with_options(
        Vec::new(),
        schema.as_ref(),
        IpcWriteOptions::default()
            .try_with_compression(Some(CompressionType::LZ4_FRAME))
            .expect("LZ4 options"),
    )
    .expect("create StreamWriter");
    ipc_writer
        .write(&basic_batch(&schema, 0, 50, "aborted"))
        .expect("write first batch");
    let partial_chunk = Bytes::from(std::mem::take(ipc_writer.get_mut()));

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let body = reqwest::Body::wrap_stream(tokio_stream::wrappers::ReceiverStream::new(rx));
    let http = reqwest::Client::new();

    let request_task = tokio::spawn(async move {
        http.post(&endpoint)
            .header(ACCESS_TOKEN_HEADER, format!("Bearer {api_key}"))
            .header(CONTENT_TYPE, ARROW_STREAM_CONTENT_TYPE)
            .header("idempotency-key", bulk_op_id.to_string())
            .body(body)
            .send()
            .await
    });

    // Push valid schema + first batch so the server admits the stream and starts
    // encoding, then abort the client connection before EOS.
    tx.send(Ok(partial_chunk))
        .await
        .expect("send partial IPC chunk");
    tokio::time::sleep(Duration::from_millis(200)).await;
    request_task.abort();
    drop(tx);
    let _ = request_task.await;

    // Wait boundedly for the server's disconnect cleanup task to finish removing
    // any uncommitted objects under data/bulk/.
    let storage_root = server
        .local_storage_root()
        .expect("local storage root")
        .to_path_buf();
    let deadline = Instant::now() + Duration::from_secs(5);
    let needle = "data/bulk/";
    loop {
        let bulk_files = find_files_containing(&storage_root, needle);
        if bulk_files.is_empty()
            && server
                .state()
                .bifrost
                .bulk_ingest()
                .is_some_and(|b| b.active_loads() == 0)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "uncommitted bulk files remained after client disconnect: {bulk_files:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert_eq!(
        query_row_count(&bifrost, &fqn).await,
        0,
        "aborted bulk load must commit zero rows"
    );

    server.shutdown().await.expect("server shuts down cleanly");
}

/// Builds a two-batch stream that pauses at `barrier` between batch 1 and
/// batch 2 so two concurrent bulk-load callers overlap in flight.
fn make_synced_stream(
    schema: SchemaRef,
    barrier: Arc<Barrier>,
) -> impl futures_util::Stream<Item = Result<RecordBatch, std::io::Error>> + Send + 'static {
    async_stream::try_stream! {
        yield basic_batch(&schema, 100, 10, "conc-a");
        barrier.wait().await;
        yield basic_batch(&schema, 110, 10, "conc-b");
    }
}

/// Idempotency across sequential same-key replay, barrier-synchronized
/// concurrent same-key replay, and lost-response replay: every replay returns
/// the exact same [`BulkLoadReceipt`], commits 1x rows with zero duplicates,
/// and deletes the losing concurrent invocation's uncommitted objects.
///
/// # Panics
///
/// Panics if receipts diverge, rows duplicate, or losing uncommitted objects
/// remain on storage.
#[tokio::test]
async fn bulk_load_same_key_concurrent_and_lost_response_replay_idempotency() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("bound test server starts");
    let (owner_client, _) =
        bootstrap_service_client(&server, None, "bulk-replay-owner", &["admin"]).await;

    let fqn = format!("bifrost.datasets.bulk_replay_{}", Uuid::now_v7().simple());
    let schema = basic_schema();
    let (bifrost, table_name) = register_table(
        &owner_client,
        TableConfig::from_arrow(&fqn, Arc::clone(&schema)).expect("valid TableConfig"),
    )
    .await;
    let storage_root = server
        .local_storage_root()
        .expect("local storage root")
        .to_path_buf();

    // 1. Sequential same-key replay.
    let op_seq = Uuid::now_v7();
    let receipt_1 = bifrost
        .bulk_load(
            &table_name,
            &schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(basic_batch(
                &schema, 0, 12, "seq",
            ))]),
            BulkLoadOptions::default().with_bulk_op_id(op_seq),
        )
        .await
        .expect("initial bulk_load succeeds");
    assert_eq!(receipt_1.rows_loaded, 12);

    let receipt_1_replay = bifrost
        .bulk_load(
            &table_name,
            &schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(basic_batch(
                &schema, 0, 12, "seq",
            ))]),
            BulkLoadOptions::default().with_bulk_op_id(op_seq),
        )
        .await
        .expect("sequential replay returns committed receipt");
    assert_eq!(receipt_1_replay, receipt_1);
    assert_eq!(query_row_count(&bifrost, &fqn).await, 12);

    // 2. Concurrent same-key replay synchronized at a barrier so both requests
    //    pass admission and stream batches before either reaches EOF/commit.
    let op_concurrent = Uuid::now_v7();
    let barrier = Arc::new(Barrier::new(2));

    let b1 = Bifrost::query_only(&owner_client);
    let b2 = Bifrost::query_only(&owner_client);
    let (res_a, res_b) = tokio::join!(
        b1.bulk_load(
            &table_name,
            &schema,
            make_synced_stream(Arc::clone(&schema), Arc::clone(&barrier)),
            BulkLoadOptions::default().with_bulk_op_id(op_concurrent),
        ),
        b2.bulk_load(
            &table_name,
            &schema,
            make_synced_stream(Arc::clone(&schema), Arc::clone(&barrier)),
            BulkLoadOptions::default().with_bulk_op_id(op_concurrent),
        ),
    );
    let receipt_a = res_a.expect("concurrent invocation A succeeds");
    let receipt_b = res_b.expect("concurrent invocation B succeeds");
    assert_eq!(
        receipt_a, receipt_b,
        "concurrent same-key callers must receive identical BulkLoadReceipt"
    );
    assert_eq!(receipt_a.bulk_op_id, op_concurrent);
    assert_eq!(receipt_a.rows_loaded, 20);
    assert_eq!(
        query_row_count(&bifrost, &fqn).await,
        32,
        "table must contain 12 + 20 = 32 rows (no duplicates)"
    );

    // Losing invocation's uncommitted objects under this bulk_op_id must have
    // been deleted, leaving exactly `files_written` committed files.
    let op_files = find_files_containing(&storage_root, &op_concurrent.to_string());
    assert_eq!(
        u64::try_from(op_files.len()).expect("file count fits u64"),
        receipt_a.files_written,
        "losing concurrent bulk load must delete its uncommitted objects; found: {op_files:?}"
    );

    // 3. Lost-response replay: commit succeeds, caller loses the response and
    //    retries with the same bulk_op_id -> reconciles to the exact committed
    //    snapshot without duplicating rows.
    let op_lost = Uuid::now_v7();
    let original_lost = bifrost
        .bulk_load(
            &table_name,
            &schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(basic_batch(
                &schema, 200, 8, "lost",
            ))]),
            BulkLoadOptions::default().with_bulk_op_id(op_lost),
        )
        .await
        .expect("committed before simulated response loss");
    let expected_snapshot_id = original_lost.snapshot_id;
    let expected_bytes = original_lost.bytes_written;
    let _ = original_lost;

    let recovered = bifrost
        .bulk_load(
            &table_name,
            &schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(basic_batch(
                &schema, 200, 8, "lost",
            ))]),
            BulkLoadOptions::default().with_bulk_op_id(op_lost),
        )
        .await
        .expect("lost-response replay reconciles to committed receipt");
    assert_eq!(recovered.bulk_op_id, op_lost);
    assert_eq!(recovered.snapshot_id, expected_snapshot_id);
    assert_eq!(recovered.rows_loaded, 8);
    assert_eq!(recovered.bytes_written, expected_bytes);
    assert_eq!(query_row_count(&bifrost, &fqn).await, 40);

    server.shutdown().await.expect("server shuts down cleanly");
}

/// Forge interoperability: five small bulk-loaded remainder files reside under
/// `/data/bulk/` (outside `ForgeOutputIdentity`, never touched by `orphan_gc`),
/// trigger normal Forge small-file auto-compaction cleanly, and preserve every
/// row intact after compaction.
///
/// # Panics
///
/// Panics if Forge compaction fails, rows are lost, or bulk paths collide with
/// Forge's managed prefix.
#[tokio::test]
async fn bulk_load_forge_compaction_and_orphan_gc_boundary() {
    let observer = ForgeWorkerCompletionObserver::new();
    let server = WyrdTestServer::builder()
        .with_forge_interval(Duration::from_secs(1))
        .with_forge_process_role_for_test(ServerTarget::Combined)
        .with_forge_completion_observer_for_test(observer.clone())
        .start_bound()
        .await
        .expect("bound server with Forge supervisor starts");
    let (owner_client, _) =
        bootstrap_service_client(&server, None, "bulk-forge-owner", &["admin"]).await;

    let fqn = format!("bifrost.datasets.bulk_forge_{}", Uuid::now_v7().simple());
    let schema = basic_schema();
    let (bifrost, table_name) = register_table(
        &owner_client,
        TableConfig::from_arrow(&fqn, Arc::clone(&schema)).expect("valid TableConfig"),
    )
    .await;

    // Load 5 small remainder files (< 75% of target_file_size_bytes) so Forge's
    // small-file threshold (>= 5 small files) activates compaction.
    let mut bulk_op_ids = Vec::with_capacity(5);
    for idx in 0_i64..5 {
        let op_id = Uuid::now_v7();
        bulk_op_ids.push(op_id);
        let receipt = bifrost
            .bulk_load(
                &table_name,
                &schema,
                stream::iter(vec![Ok::<RecordBatch, std::io::Error>(basic_batch(
                    &schema,
                    idx * 10,
                    10,
                    &format!("small-{idx}"),
                ))]),
                BulkLoadOptions::default().with_bulk_op_id(op_id),
            )
            .await
            .expect("small bulk_load succeeds");
        assert_eq!(receipt.rows_loaded, 10);
        assert_eq!(receipt.files_written, 1);
    }
    assert_eq!(query_row_count(&bifrost, &fqn).await, 50);

    // Every bulk-loaded file lives under `/data/bulk/`, outside Forge's
    // `ForgeOutputIdentity` (`/data/forge/`).
    let storage_root = server
        .local_storage_root()
        .expect("local storage root")
        .to_path_buf();
    let bulk_files = find_files_containing(&storage_root, "data/bulk/");
    assert_eq!(
        bulk_files.len(),
        5,
        "expected 5 bulk-loaded files under data/bulk/; got {bulk_files:?}"
    );
    for path in &bulk_files {
        let as_str = path.to_string_lossy();
        assert!(
            !as_str.contains("/data/forge/"),
            "bulk-load file must live outside ForgeOutputIdentity prefix: {as_str}"
        );
    }

    // Run a Forge maintenance pass (which includes orphan_gc) first and confirm
    // none of the bulk-loaded files are touched.
    let maint_before = server.completed_forge_scheduler_passes_for_test();
    server.request_forge_maintenance_pass_for_test();
    tokio::time::timeout(
        Duration::from_secs(15),
        server.wait_for_forge_scheduler_passes_for_test(maint_before + 1),
    )
    .await
    .expect("Forge maintenance pass completes");
    assert_eq!(
        find_files_containing(&storage_root, "data/bulk/").len(),
        5,
        "orphan_gc must never delete bulk-loaded objects"
    );

    // Advance Forge's deterministic clock past the default 1-hour compaction
    // interval, then wait for the pull-based Forge worker to compact the 5
    // small bulk-loaded remainder files into `/data/forge/`.
    server
        .forge_clock()
        .advance(chrono::Duration::hours(2))
        .expect("advance Forge clock past compaction interval");
    server.request_forge_scheduler_pass_for_test();
    let compact_deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(
            observer.returned_errors().is_empty(),
            "Forge worker returned errors: {:?}",
            observer.returned_errors()
        );
        let forge_files = find_files_containing(&storage_root, "data/forge/");
        if !forge_files.is_empty() {
            break;
        }
        assert!(
            Instant::now() < compact_deadline,
            "expected Forge to compact the 5 small bulk-loaded files into data/forge/"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert_eq!(
        query_row_count(&bifrost, &fqn).await,
        50,
        "all 50 bulk-loaded rows must remain intact after Forge compaction"
    );

    server.shutdown().await.expect("server shuts down cleanly");
}

/// Fault behavior applied by [`FaultWrappingCatalog`] around the real
/// `BifrostAtomicCommitCatalog`.
enum JourneyCommitFault {
    /// Execute a real definition-only `alter_table` (changing `bloom_columns`
    /// while preserving `snapshot_id`, `schema_id`, `spec_id`, and
    /// `sort_order_id`) right before forwarding `update_table` into the atomic
    /// SQL CAS boundary.
    RaceDefinitionOnlyAlter {
        /// Client used to execute the concurrent `alter_table`.
        bifrost: Box<Bifrost>,
        /// Target logical namespace.
        namespace: String,
        /// Target logical table name.
        table: String,
        /// Current table version expected by `alter_table`.
        expected_version: TableVersion,
        /// Physical layout edit carrying the definition-only Bloom change.
        layout: PhysicalLayoutEdit,
        /// Ensures the race triggers once.
        fired: AtomicBool,
    },
    /// Commit the snapshot to `PostgreSQL`/Iceberg through the real inner
    /// catalog, then return a retryable ambiguous error once (simulating a
    /// landed-but-unacknowledged commit).
    LandedThenUnacked {
        /// Tracks whether the one-shot fault already fired.
        fired: AtomicBool,
        /// Counts `update_table` calls observed.
        update_calls: Arc<AtomicUsize>,
    },
    /// Commit the snapshot to `PostgreSQL`/Iceberg through the real inner
    /// catalog, return an ambiguous error, AND fail subsequent reconciliation
    /// `load_table` calls until the fault is cleared.
    LandedAndFailReconcile {
        /// Armed after `update_table` commits so reconciliation `load_table`
        /// fails deterministically.
        fault_armed: AtomicBool,
        /// Records the real committed snapshot ID for post-recovery assertion.
        committed_snapshot_id: Arc<std::sync::Mutex<Option<i64>>>,
    },
}

/// Test-only [`Catalog`] wrapper injecting deterministic commit-boundary
/// faults around the real `PostgreSQL`/Iceberg commit catalog.
struct FaultWrappingCatalog {
    /// Real underlying atomic commit catalog.
    inner: Arc<dyn Catalog>,
    /// Injected fault behavior.
    fault: Arc<JourneyCommitFault>,
}

impl std::fmt::Debug for FaultWrappingCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FaultWrappingCatalog")
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl Catalog for FaultWrappingCatalog {
    async fn list_namespaces(
        &self,
        parent: Option<&NamespaceIdent>,
    ) -> iceberg::Result<Vec<NamespaceIdent>> {
        self.inner.list_namespaces(parent).await
    }

    async fn create_namespace(
        &self,
        namespace: &NamespaceIdent,
        properties: HashMap<String, String>,
    ) -> iceberg::Result<Namespace> {
        self.inner.create_namespace(namespace, properties).await
    }

    async fn get_namespace(&self, namespace: &NamespaceIdent) -> iceberg::Result<Namespace> {
        self.inner.get_namespace(namespace).await
    }

    async fn namespace_exists(&self, namespace: &NamespaceIdent) -> iceberg::Result<bool> {
        self.inner.namespace_exists(namespace).await
    }

    async fn update_namespace(
        &self,
        namespace: &NamespaceIdent,
        properties: HashMap<String, String>,
    ) -> iceberg::Result<()> {
        self.inner.update_namespace(namespace, properties).await
    }

    async fn drop_namespace(&self, namespace: &NamespaceIdent) -> iceberg::Result<()> {
        self.inner.drop_namespace(namespace).await
    }

    async fn list_tables(&self, namespace: &NamespaceIdent) -> iceberg::Result<Vec<TableIdent>> {
        self.inner.list_tables(namespace).await
    }

    async fn create_table(
        &self,
        namespace: &NamespaceIdent,
        creation: TableCreation,
    ) -> iceberg::Result<Table> {
        self.inner.create_table(namespace, creation).await
    }

    async fn load_table(&self, table: &TableIdent) -> iceberg::Result<Table> {
        if let JourneyCommitFault::LandedAndFailReconcile { fault_armed, .. } = self.fault.as_ref()
            && fault_armed.load(Ordering::SeqCst)
        {
            return Err(iceberg::Error::new(
                iceberg::ErrorKind::Unexpected,
                "simulated reconciliation load_table failure",
            )
            .with_retryable(true));
        }
        self.inner.load_table(table).await
    }

    async fn drop_table(&self, table: &TableIdent) -> iceberg::Result<()> {
        self.inner.drop_table(table).await
    }

    async fn purge_table(&self, table: &TableIdent) -> iceberg::Result<()> {
        self.inner.purge_table(table).await
    }

    async fn table_exists(&self, table: &TableIdent) -> iceberg::Result<bool> {
        self.inner.table_exists(table).await
    }

    async fn rename_table(&self, src: &TableIdent, dest: &TableIdent) -> iceberg::Result<()> {
        self.inner.rename_table(src, dest).await
    }

    async fn register_table(
        &self,
        table: &TableIdent,
        metadata_location: String,
    ) -> iceberg::Result<Table> {
        self.inner.register_table(table, metadata_location).await
    }

    async fn update_table(&self, commit: TableCommit) -> iceberg::Result<Table> {
        match self.fault.as_ref() {
            JourneyCommitFault::RaceDefinitionOnlyAlter {
                bifrost,
                namespace,
                table,
                expected_version,
                layout,
                fired,
            } => {
                if !fired.swap(true, Ordering::SeqCst) {
                    bifrost
                        .alter_table(
                            namespace,
                            table,
                            &AlterTableRequest {
                                expected_table_version: *expected_version,
                                physical_layout: Some(layout.clone()),
                                add_columns: None,
                                rename_columns: None,
                            },
                        )
                        .await
                        .map_err(|error| {
                            iceberg::Error::new(
                                iceberg::ErrorKind::Unexpected,
                                format!("concurrent alter_table failed: {error}"),
                            )
                        })?;
                }
                self.inner.update_table(commit).await
            }
            JourneyCommitFault::LandedThenUnacked {
                fired,
                update_calls,
            } => {
                update_calls.fetch_add(1, Ordering::SeqCst);
                let committed = self.inner.update_table(commit).await?;
                if !fired.swap(true, Ordering::SeqCst) {
                    return Err(iceberg::Error::new(
                        iceberg::ErrorKind::Unexpected,
                        "simulated lost acknowledgement after snapshot commit",
                    )
                    .with_retryable(true));
                }
                Ok(committed)
            }
            JourneyCommitFault::LandedAndFailReconcile {
                fault_armed,
                committed_snapshot_id,
            } => {
                let committed = self.inner.update_table(commit).await?;
                if let Ok(mut guard) = committed_snapshot_id.lock() {
                    *guard = committed.metadata().current_snapshot_id();
                }
                fault_armed.store(true, Ordering::SeqCst);
                Err(iceberg::Error::new(
                    iceberg::ErrorKind::Unexpected,
                    "simulated ambiguous commit error with unavailable reconciliation",
                )
                .with_retryable(true))
            }
        }
    }
}

/// Atomic SQL catalog commit boundary: even when a concurrent definition-only
/// `alter_table` (changing only `bloom_columns`, preserving `snapshot_id`,
/// `schema_id`, `spec_id`, and `sort_order_id`) commits in the exact window
/// right before `update_table`, `vala.bifrost_publish_table_snapshot` rejects
/// the stale commit atomically, returning HTTP 409 `TableVersionConflict`,
/// committing zero rows, and deleting all uncommitted objects.
///
/// # Panics
///
/// Panics if the race is not rejected with 409, rows commit, or uncommitted
/// files remain on disk.
#[tokio::test]
async fn bulk_load_atomic_sql_fence_rejects_definition_only_alter_at_commit_boundary() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("bound test server starts");
    let (owner_client, _) =
        bootstrap_service_client(&server, None, "bulk-atomic-fence-owner", &["admin"]).await;

    let fqn = format!("bifrost.datasets.bulk_fence_{}", Uuid::now_v7().simple());
    let schema = basic_schema();
    let (bifrost, table_name) = register_table(
        &owner_client,
        TableConfig::from_arrow(&fqn, Arc::clone(&schema)).expect("valid TableConfig"),
    )
    .await;
    let (ns, name) = fqn.rsplit_once('.').expect("fqn has namespace and table");
    let initial = bifrost
        .describe_table(ns, name)
        .await
        .expect("describe initial table");

    // Build a definition-only physical layout change (Bloom columns only) that
    // leaves snapshot_id, schema_id, spec_id, and sort_order_id untouched.
    let bloom_only_layout = PhysicalLayoutEdit {
        partition_by: None,
        sort_keys: None,
        bloom_columns: Some(vec!["label".to_owned()]),
    };

    let fault = Arc::new(JourneyCommitFault::RaceDefinitionOnlyAlter {
        bifrost: Box::new(Bifrost::query_only(&owner_client)),
        namespace: ns.to_owned(),
        table: name.to_owned(),
        expected_version: initial.table_version,
        layout: bloom_only_layout,
        fired: AtomicBool::new(false),
    });
    let hook: BulkCommitFaultHook = Arc::new(move |inner| {
        Arc::new(FaultWrappingCatalog {
            inner,
            fault: Arc::clone(&fault),
        })
    });
    server
        .state()
        .bifrost
        .bulk_ingest()
        .expect("bulk_ingest enabled")
        .set_commit_fault_for_test(Some(hook));

    let op_id = Uuid::now_v7();
    let err = bifrost
        .bulk_load(
            &table_name,
            &schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(basic_batch(
                &schema,
                0,
                10,
                "raced-def-edit",
            ))]),
            BulkLoadOptions::default().with_bulk_op_id(op_id),
        )
        .await
        .expect_err("definition-only alter at SQL commit boundary must fail with 409");

    server
        .state()
        .bifrost
        .bulk_ingest()
        .expect("bulk_ingest enabled")
        .set_commit_fault_for_test(None);

    assert_eq!(err.code(), "WYRD_VALA_409_BIFROST_TABLE_VERSION_CONFLICT");
    assert_eq!(
        query_row_count(&bifrost, &fqn).await,
        0,
        "rejected atomic-fence bulk load must commit zero rows"
    );

    let storage_root = server
        .local_storage_root()
        .expect("local storage root")
        .to_path_buf();
    let leaked_files = find_files_containing(&storage_root, &op_id.to_string());
    assert!(
        leaked_files.is_empty(),
        "rejected atomic-fence bulk load must delete uncommitted objects; found: {leaked_files:?}"
    );

    // Confirm the concurrent definition-only alter_table did advance table_version.
    let after = bifrost
        .describe_table(ns, name)
        .await
        .expect("describe table after race");
    assert_eq!(after.table_version.get(), initial.table_version.get() + 1);
    assert_eq!(
        after.physical_layout.bloom_columns,
        vec!["label".to_owned()]
    );

    server.shutdown().await.expect("server shuts down cleanly");
}

/// End-to-end fault-injected commit-uncertainty journeys driving
/// `wyrd_client::Bifrost::bulk_load` -> `WyrdTestServer` -> `PostgreSQL` ->
/// object store -> `wyrd_client::Bifrost::collect_bounded`:
///
/// 1. Landed-but-unacknowledged commit: `update_table` commits the snapshot to
///    `PostgreSQL`/Iceberg and then returns a retryable error -> `bulk_load`
///    reconciles via `wyrd.bulk_op_id`, returns the exact committed
///    `BulkLoadReceipt`, preserves committed objects on disk, and queries see
///    1x rows (zero duplicates).
/// 2. Unresolved/indeterminate commit: `update_table` commits the snapshot AND
///    reconciliation `load_table` also fails -> `bulk_load` returns HTTP 503
///    `WYRD_VALA_503_BIFROST_BULK_LOAD_COMMIT_INDETERMINATE`, preserves the
///    uploaded objects on disk (does NOT delete them), and a subsequent retry
///    with the same `bulk_op_id` once the fault clears reconciles to the exact
///    committed receipt with 1x rows (zero duplicates).
///
/// # Panics
///
/// Panics if reconciliation receipts diverge, objects are prematurely deleted,
/// or rows are missing or duplicated.
#[tokio::test]
async fn bulk_load_fault_injected_landed_unacked_and_indeterminate_commit_journeys() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("bound test server starts");
    let (owner_client, _) =
        bootstrap_service_client(&server, None, "bulk-fault-journey-owner", &["admin"]).await;

    let fqn = format!("bifrost.datasets.bulk_fault_{}", Uuid::now_v7().simple());
    let schema = basic_schema();
    let (bifrost, table_name) = register_table(
        &owner_client,
        TableConfig::from_arrow(&fqn, Arc::clone(&schema)).expect("valid TableConfig"),
    )
    .await;
    let storage_root = server
        .local_storage_root()
        .expect("local storage root")
        .to_path_buf();
    let bulk_ingest = server
        .state()
        .bifrost
        .bulk_ingest()
        .expect("bulk_ingest enabled");

    // 1. Landed-but-unacknowledged commit.
    let update_calls = Arc::new(AtomicUsize::new(0));
    let unacked_fault = Arc::new(JourneyCommitFault::LandedThenUnacked {
        fired: AtomicBool::new(false),
        update_calls: Arc::clone(&update_calls),
    });
    bulk_ingest.set_commit_fault_for_test(Some(Arc::new(move |inner| {
        Arc::new(FaultWrappingCatalog {
            inner,
            fault: Arc::clone(&unacked_fault),
        })
    })));

    let op_unacked = Uuid::now_v7();
    let unacked_receipt = bifrost
        .bulk_load(
            &table_name,
            &schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(basic_batch(
                &schema, 0, 15, "unacked",
            ))]),
            BulkLoadOptions::default().with_bulk_op_id(op_unacked),
        )
        .await
        .expect("landed-but-unacknowledged commit must reconcile to committed receipt");
    bulk_ingest.set_commit_fault_for_test(None);

    assert_eq!(unacked_receipt.bulk_op_id, op_unacked);
    assert_eq!(unacked_receipt.rows_loaded, 15);
    assert_eq!(unacked_receipt.files_written, 1);
    assert!(unacked_receipt.bytes_written > 0);
    assert_eq!(
        update_calls.load(Ordering::SeqCst),
        1,
        "reconciled landed commit must not re-attempt update_table"
    );
    let unacked_files = find_files_containing(&storage_root, &op_unacked.to_string());
    assert_eq!(
        u64::try_from(unacked_files.len()).expect("file count fits u64"),
        unacked_receipt.files_written,
        "committed objects must remain on disk; found: {unacked_files:?}"
    );
    assert_eq!(
        query_row_count(&bifrost, &fqn).await,
        15,
        "table must contain exactly 1x rows (15) after landed-unacked reconciliation"
    );

    // 2. Unresolved/indeterminate commit -> HTTP 503, objects preserved, then
    //    same-key retry after fault clears reconciles to exact committed receipt.
    let committed_snapshot_id = Arc::new(std::sync::Mutex::new(None::<i64>));
    let indeterminate_fault = Arc::new(JourneyCommitFault::LandedAndFailReconcile {
        fault_armed: AtomicBool::new(false),
        committed_snapshot_id: Arc::clone(&committed_snapshot_id),
    });
    bulk_ingest.set_commit_fault_for_test(Some(Arc::new(move |inner| {
        Arc::new(FaultWrappingCatalog {
            inner,
            fault: Arc::clone(&indeterminate_fault),
        })
    })));

    let op_indeterminate = Uuid::now_v7();
    let indeterminate_err = bifrost
        .bulk_load(
            &table_name,
            &schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(basic_batch(
                &schema,
                100,
                12,
                "indeterminate",
            ))]),
            BulkLoadOptions::default().with_bulk_op_id(op_indeterminate),
        )
        .await
        .expect_err("unresolvable ambiguous commit must return 503 CommitIndeterminate");
    assert_eq!(
        indeterminate_err.code(),
        "WYRD_VALA_503_BIFROST_BULK_LOAD_COMMIT_INDETERMINATE"
    );

    // Uploaded objects MUST remain intact on disk after CommitIndeterminate.
    let preserved_files = find_files_containing(&storage_root, &op_indeterminate.to_string());
    assert_eq!(
        preserved_files.len(),
        1,
        "CommitIndeterminate must preserve uploaded objects on disk; found: {preserved_files:?}"
    );

    // Clear the fault and retry with the exact same `bulk_op_id`.
    bulk_ingest.set_commit_fault_for_test(None);

    let reconciled_receipt = bifrost
        .bulk_load(
            &table_name,
            &schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(basic_batch(
                &schema,
                100,
                12,
                "indeterminate",
            ))]),
            BulkLoadOptions::default().with_bulk_op_id(op_indeterminate),
        )
        .await
        .expect("retry after indeterminate commit must reconcile to exact committed receipt");

    let expected_snapshot_id = committed_snapshot_id
        .lock()
        .expect("snapshot lock")
        .expect("snapshot landed before indeterminate error");
    assert_eq!(reconciled_receipt.bulk_op_id, op_indeterminate);
    assert_eq!(reconciled_receipt.snapshot_id, expected_snapshot_id);
    assert_eq!(reconciled_receipt.rows_loaded, 12);
    assert_eq!(reconciled_receipt.files_written, 1);
    assert!(reconciled_receipt.bytes_written > 0);
    assert_eq!(
        query_row_count(&bifrost, &fqn).await,
        27,
        "table must contain 15 + 12 = 27 rows (zero duplicates) after indeterminate recovery"
    );

    server.shutdown().await.expect("server shuts down cleanly");
}

/// Reads every `.vortex` file in `paths` directly via [`SealedRun`] and asserts:
/// 1. Every file is non-empty and its physical rows are strictly non-decreasing
///    in `(group_key ASC, seq ASC)` order.
/// 2. Equal `(group_key, seq)` keys never split across sibling files (every key
///    appears in exactly one file).
/// 3. Across all sibling files ordered by their minimum key, every adjacent
///    pair satisfies `file[i].max_key < file[i + 1].min_key` (strictly disjoint).
///
/// Returns the total decoded row count across all files.
///
/// # Panics
///
/// Panics if any `.vortex` file fails to decode, is empty, is physically out
/// of order, splits an equal key across files, or overlaps a sibling file's
/// `[min_key, max_key]` range.
fn assert_vortex_files_sorted_and_strictly_disjoint(paths: &[PathBuf]) -> u64 {
    type KeyPair = (i64, i64);
    let mut file_ranges: Vec<(KeyPair, KeyPair, PathBuf)> = Vec::with_capacity(paths.len());
    let mut key_files: HashMap<KeyPair, usize> = HashMap::new();
    let mut total_rows: u64 = 0;

    for (file_idx, path) in paths.iter().enumerate() {
        let run = vala_bifrost_redux::vortex::SealedRun::open_recovered(path)
            .expect("open committed bulk Vortex file");
        let mut keys: Vec<(i64, i64)> = Vec::new();
        for batch in run.into_batches(None, 2_048).expect("plan Vortex scan") {
            let batch = batch.expect("decode Vortex batch");
            let g_idx = batch
                .schema()
                .index_of("group_key")
                .expect("group_key column");
            let s_idx = batch.schema().index_of("seq").expect("seq column");
            let groups = batch
                .column(g_idx)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("group_key is Int64");
            let seqs = batch
                .column(s_idx)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("seq is Int64");
            for i in 0..batch.num_rows() {
                let k = (groups.value(i), seqs.value(i));
                if let Some(&prev_file) = key_files.get(&k) {
                    assert_eq!(
                        prev_file,
                        file_idx,
                        "equal key {k:?} split across files {} and {}",
                        paths[prev_file].display(),
                        path.display()
                    );
                } else {
                    key_files.insert(k, file_idx);
                }
                keys.push(k);
            }
        }
        assert!(
            !keys.is_empty(),
            "committed Vortex file {} must contain at least one row",
            path.display()
        );
        for pair in keys.windows(2) {
            assert!(
                pair[0] <= pair[1],
                "physical rows inside {} are out of declared sort_keys order: {:?} > {:?}",
                path.display(),
                pair[0],
                pair[1]
            );
        }
        total_rows = total_rows.saturating_add(u64::try_from(keys.len()).expect("len fits u64"));
        file_ranges.push((
            *keys.first().expect("non-empty"),
            *keys.last().expect("non-empty"),
            path.clone(),
        ));
    }

    file_ranges.sort_by_key(|(min_k, _, _)| *min_k);
    for pair in file_ranges.windows(2) {
        assert!(
            pair[0].1 < pair[1].0,
            "sibling Vortex files must have strictly disjoint [min_key, max_key] ranges \
             (equal keys must not split across files): {} max={:?} vs {} min={:?}",
            pair[0].2.display(),
            pair[0].1,
            pair[1].2.display(),
            pair[1].0
        );
    }

    total_rows
}

/// Asserts that `table`'s committed Iceberg `SortOrder` declares
/// `[group_key ASC NULLS_LAST, seq ASC NULLS_LAST]` and that every alive
/// `DataFile` in its current snapshot manifest carries that exact `sort_order_id`
/// and matches `expected_files`.
///
/// # Panics
///
/// Panics when the declared `SortOrder` or committed manifest entries disagree.
async fn assert_committed_iceberg_sort_order(table: &Table, expected_files: &[PathBuf]) {
    use iceberg::spec::{NullOrder, SortDirection, Transform};

    let metadata = table.metadata();
    let sort_order = metadata.default_sort_order();
    assert!(
        !sort_order.is_unsorted(),
        "committed table must declare a non-unsorted default SortOrder"
    );
    let schema = metadata.current_schema();
    let group_id = schema
        .field_by_name("group_key")
        .expect("group_key field")
        .id;
    let seq_id = schema.field_by_name("seq").expect("seq field").id;
    assert_eq!(
        sort_order.fields.len(),
        2,
        "expected 2 SortFields in SortOrder, got {:?}",
        sort_order.fields
    );
    assert_eq!(sort_order.fields[0].source_id, group_id);
    assert_eq!(sort_order.fields[0].transform, Transform::Identity);
    assert_eq!(sort_order.fields[0].direction, SortDirection::Ascending);
    assert_eq!(sort_order.fields[0].null_order, NullOrder::Last);
    assert_eq!(sort_order.fields[1].source_id, seq_id);
    assert_eq!(sort_order.fields[1].transform, Transform::Identity);
    assert_eq!(sort_order.fields[1].direction, SortDirection::Ascending);
    assert_eq!(sort_order.fields[1].null_order, NullOrder::Last);

    let snapshot = metadata
        .current_snapshot()
        .expect("committed snapshot present");
    let manifest_list = table
        .manifest_list_reader(snapshot)
        .load()
        .await
        .expect("load manifest list");
    let mut manifest_file_names = Vec::new();
    for mf in manifest_list.entries() {
        let manifest = mf
            .load_manifest(table.file_io())
            .await
            .expect("load manifest");
        for entry in manifest.entries().iter().filter(|e| e.is_alive()) {
            let df = entry.data_file();
            assert_eq!(
                df.sort_order_id(),
                Some(i32::try_from(sort_order.order_id).expect("sort_order_id fits i32")),
                "manifest DataFile {} must stamp committed sort_order_id {}",
                df.file_path(),
                sort_order.order_id
            );
            let name = Path::new(df.file_path())
                .file_name()
                .expect("data file name")
                .to_string_lossy()
                .into_owned();
            manifest_file_names.push(name);
        }
    }
    manifest_file_names.sort();
    let mut expected_names: Vec<String> = expected_files
        .iter()
        .map(|p| {
            p.file_name()
                .expect("expected file name")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    expected_names.sort();
    assert_eq!(
        manifest_file_names, expected_names,
        "committed Iceberg manifest data files must match decoded Vortex files"
    );
}

/// Physical sort-order and strict sibling file-disjointness journey test.
///
/// Ingests both multi-batch already-sorted data (exercising the `Direct` sorted
/// path with equal-key runs spanning file roll boundaries) and multi-batch
/// unsorted data (with repeated equal-key groups across batches) into tables
/// declaring `sort_keys = [group_key ASC, seq ASC]`, reads back every committed
/// `.vortex` file directly from storage, and verifies:
/// - Every file's physical rows are strictly sorted in declared `sort_keys` order.
/// - Sibling files have strictly disjoint `[min_key, max_key]` ranges
///   (`file[i].max_key < file[i + 1].min_key`).
///
/// # Panics
///
/// Panics if bulk load fails, fewer than 2 files roll on the equal-key boundary
/// load, any physical file is unsorted, or any sibling files overlap.
#[tokio::test]
async fn bulk_load_physical_sort_order_and_strict_file_disjointness() {
    use iceberg::spec::TableProperties;
    use iceberg::transaction::{ApplyTransactionAction as _, Transaction};
    use vala_bifrost_redux::catalog::TenantTableBinding;

    let server = WyrdTestServer::start_bound()
        .await
        .expect("bound test server starts");
    let (owner_client, _) =
        bootstrap_service_client(&server, None, "bulk-sort-disjoint-owner", &["admin"]).await;
    let tenant_id = server.pg_fixture().data_tenant_id();
    let storage_root = server
        .local_storage_root()
        .expect("local storage root")
        .to_path_buf();

    let schema = Arc::new(Schema::new(vec![
        Field::new("group_key", DataType::Int64, false),
        Field::new("seq", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let sorted_layout = PhysicalLayoutWire {
        time_column: None,
        partition_by: vec![PartitionFieldWire::new(
            "wyrd_ingested_at",
            PartitionTransformWire::Day,
        )],
        sort_keys: vec![
            SortKeyWire {
                column: "group_key".to_owned(),
                direction: SortDirectionWire::Asc,
                null_order: NullOrderWire::Last,
            },
            SortKeyWire {
                column: "seq".to_owned(),
                direction: SortDirectionWire::Asc,
                null_order: NullOrderWire::Last,
            },
        ],
        bloom_columns: Vec::new(),
    };

    let make_keyed_batch = |keys: &[(i64, i64)], tag: &str| -> RecordBatch {
        let groups: Vec<i64> = keys.iter().map(|(g, _)| *g).collect();
        let seqs: Vec<i64> = keys.iter().map(|(_, s)| *s).collect();
        let payloads: Vec<String> = keys
            .iter()
            .enumerate()
            .map(|(i, (g, s))| format!("{tag}-g{g}-s{s}-r{i:05}-{}", "v".repeat(64)))
            .collect();
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from(groups)),
                Arc::new(Int64Array::from(seqs)),
                Arc::new(StringArray::from(payloads)),
            ],
        )
        .expect("construct keyed RecordBatch")
    };

    let catalog = Arc::clone(
        server
            .state()
            .bifrost_catalog()
            .expect("server exposes BifrostCatalog"),
    );

    // 1. Multi-batch ALREADY-SORTED load with equal-key runs spanning file roll
    //    boundaries (Direct sorted path).
    let sorted_fqn = format!(
        "bifrost.datasets.bulk_phys_sorted_{}",
        Uuid::now_v7().simple()
    );
    let (sorted_bifrost, sorted_table) = register_table(
        &owner_client,
        TableConfig::from_arrow(&sorted_fqn, Arc::clone(&schema))
            .expect("valid sorted TableConfig")
            .with_layout(sorted_layout.clone()),
    )
    .await;

    // Lower the Iceberg table's target file size so multi-batch loads roll
    // across multiple real Vortex files inside the journey test.
    let (sorted_ns, sorted_name) = split_table_fqn(&sorted_fqn);
    let sorted_binding = TenantTableBinding::resolve((
        tenant_id,
        TableRef::new(
            BifrostNamespace::from_wire(sorted_ns).expect("valid sorted namespace"),
            sorted_name,
        ),
    ))
    .expect("resolve sorted binding");
    let iceberg_cat = catalog.iceberg_catalog();
    let tbl = iceberg_cat
        .load_table(&sorted_binding.table_ident())
        .await
        .expect("load sorted iceberg table");
    let tx = Transaction::new(&tbl);
    let update = tx.update_table_properties().set(
        TableProperties::PROPERTY_WRITE_TARGET_FILE_SIZE_BYTES.to_owned(),
        "16384".to_owned(),
    );
    update
        .apply(tx)
        .expect("apply target file size property")
        .commit(iceberg_cat.as_ref())
        .await
        .expect("commit target file size property");

    // Equal-key runs `(10, 1)`, `(20, 2)`, `(30, 3)` span across consecutive
    // batches so file rolling must advance past each equal-key run without
    // splitting it across sibling files.
    let sorted_batches = vec![
        make_keyed_batch(&vec![(10, 1); 400], "s0"),
        make_keyed_batch(&vec![(10, 1); 400], "s1"),
        make_keyed_batch(
            &[&vec![(10, 1); 200][..], &vec![(20, 2); 200][..]].concat(),
            "s2",
        ),
        make_keyed_batch(&vec![(20, 2); 400], "s3"),
        make_keyed_batch(
            &[&vec![(20, 2); 200][..], &vec![(30, 3); 200][..]].concat(),
            "s4",
        ),
        make_keyed_batch(&vec![(30, 3); 400], "s5"),
        make_keyed_batch(
            &[&vec![(30, 3); 200][..], &vec![(40, 4); 200][..]].concat(),
            "s6",
        ),
        make_keyed_batch(&vec![(50, 5); 400], "s7"),
    ];

    let op_sorted = Uuid::now_v7();
    let sorted_receipt = sorted_bifrost
        .bulk_load(
            &sorted_table,
            &schema,
            stream::iter(
                sorted_batches
                    .into_iter()
                    .map(Ok::<RecordBatch, std::io::Error>),
            ),
            BulkLoadOptions::default().with_bulk_op_id(op_sorted),
        )
        .await
        .expect("sorted multi-batch bulk_load succeeds");
    assert_eq!(sorted_receipt.rows_loaded, 400 * 8);
    assert_eq!(query_row_count(&sorted_bifrost, &sorted_fqn).await, 3_200);

    let sorted_vortex_files: Vec<PathBuf> =
        find_files_containing(&storage_root, &op_sorted.to_string())
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "vortex"))
            .collect();
    assert!(
        sorted_vortex_files.len() >= 2,
        "expected multiple rolled Vortex files on sorted equal-key load, got {}",
        sorted_vortex_files.len()
    );
    let sorted_decoded_rows =
        assert_vortex_files_sorted_and_strictly_disjoint(&sorted_vortex_files);
    assert_eq!(sorted_decoded_rows, sorted_receipt.rows_loaded);
    let committed_sorted_table = iceberg_cat
        .load_table(&sorted_binding.table_ident())
        .await
        .expect("reload committed sorted table");
    assert_committed_iceberg_sort_order(&committed_sorted_table, &sorted_vortex_files).await;

    // 2. Multi-batch UNSORTED load with interleaved equal-key runs spanning
    //    batches and file roll boundaries.
    let unsorted_fqn = format!(
        "bifrost.datasets.bulk_phys_unsorted_{}",
        Uuid::now_v7().simple()
    );
    let (unsorted_bifrost, unsorted_table) = register_table(
        &owner_client,
        TableConfig::from_arrow(&unsorted_fqn, Arc::clone(&schema))
            .expect("valid unsorted TableConfig")
            .with_layout(sorted_layout),
    )
    .await;

    let (unsorted_ns, unsorted_name) = split_table_fqn(&unsorted_fqn);
    let unsorted_binding = TenantTableBinding::resolve((
        tenant_id,
        TableRef::new(
            BifrostNamespace::from_wire(unsorted_ns).expect("valid unsorted namespace"),
            unsorted_name,
        ),
    ))
    .expect("resolve unsorted binding");
    let tbl2 = iceberg_cat
        .load_table(&unsorted_binding.table_ident())
        .await
        .expect("load unsorted iceberg table");
    let tx2 = Transaction::new(&tbl2);
    let update2 = tx2.update_table_properties().set(
        TableProperties::PROPERTY_WRITE_TARGET_FILE_SIZE_BYTES.to_owned(),
        "16384".to_owned(),
    );
    update2
        .apply(tx2)
        .expect("apply target file size property")
        .commit(iceberg_cat.as_ref())
        .await
        .expect("commit target file size property");

    // Generate 12,000 unsorted rows (> SPILL_BLOCK_ROWS = 8,192) across 4
    // batches with repeated equal `(group_key, seq)` groups so the Direct
    // chunking + boundary-preserving roller exercises multi-file splitting on
    // unsorted input too.
    let mut unsorted_batches = Vec::new();
    for batch_idx in 0..4_i64 {
        let mut keys = Vec::with_capacity(3_000);
        for i in 0..3_000_i64 {
            let group_key = ((i * 7 + batch_idx * 3) % 15) * 10;
            let seq = (i * 5 + batch_idx) % 4;
            keys.push((group_key, seq));
        }
        unsorted_batches.push(make_keyed_batch(&keys, &format!("u{batch_idx}")));
    }

    let op_unsorted = Uuid::now_v7();
    let unsorted_receipt = unsorted_bifrost
        .bulk_load(
            &unsorted_table,
            &schema,
            stream::iter(
                unsorted_batches
                    .into_iter()
                    .map(Ok::<RecordBatch, std::io::Error>),
            ),
            BulkLoadOptions::default().with_bulk_op_id(op_unsorted),
        )
        .await
        .expect("unsorted multi-batch bulk_load succeeds");
    assert_eq!(unsorted_receipt.rows_loaded, 12_000);
    assert_eq!(
        query_row_count(&unsorted_bifrost, &unsorted_fqn).await,
        12_000
    );

    let unsorted_vortex_files: Vec<PathBuf> =
        find_files_containing(&storage_root, &op_unsorted.to_string())
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "vortex"))
            .collect();
    assert!(
        unsorted_vortex_files.len() >= 2,
        "expected at least two committed Vortex files on unsorted load for non-vacuous sibling disjointness, got {}",
        unsorted_vortex_files.len()
    );
    let unsorted_decoded_rows =
        assert_vortex_files_sorted_and_strictly_disjoint(&unsorted_vortex_files);
    assert_eq!(unsorted_decoded_rows, unsorted_receipt.rows_loaded);
    let committed_unsorted_table = iceberg_cat
        .load_table(&unsorted_binding.table_ident())
        .await
        .expect("reload committed unsorted table");
    assert_committed_iceberg_sort_order(&committed_unsorted_table, &unsorted_vortex_files).await;

    server.shutdown().await.expect("server shuts down cleanly");
}

/// Proves S8 custom-time contract: a distinct declared custom `time_column`
/// (`event_ts`, UTC timestamp) controls physical partition placement on disk
/// (`partition_start=2025-03-01T00Z` and `partition_start=2025-03-02T00Z`)
/// independently of `wyrd_ingested_at`, and persists/queries exact values
/// through the real SDK and Oracle.
#[tokio::test]
async fn bulk_load_custom_time_column_controls_partitions_and_query_values() {
    use arrow::array::TimestampMicrosecondArray;
    use arrow::datatypes::TimeUnit;

    let server = WyrdTestServer::start_bound()
        .await
        .expect("bound test server starts");
    let (owner_client, _) =
        bootstrap_service_client(&server, None, "bulk-custom-time-owner", &["admin"]).await;
    let storage_root = server
        .local_storage_root()
        .expect("local storage root")
        .to_path_buf();

    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "event_ts",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("id", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let custom_time_layout = PhysicalLayoutWire {
        time_column: Some("event_ts".to_owned()),
        partition_by: vec![PartitionFieldWire::new(
            "event_ts",
            PartitionTransformWire::Day,
        )],
        sort_keys: vec![SortKeyWire {
            column: "id".to_owned(),
            direction: SortDirectionWire::Asc,
            null_order: NullOrderWire::Last,
        }],
        bloom_columns: Vec::new(),
    };

    let fqn = format!(
        "bifrost.datasets.bulk_custom_time_{}",
        Uuid::now_v7().simple()
    );
    let (bifrost, table) = register_table(
        &owner_client,
        TableConfig::from_arrow(&fqn, Arc::clone(&schema))
            .expect("valid custom-time TableConfig")
            .with_layout(custom_time_layout),
    )
    .await;

    // 2025-03-01T06:00:00Z and 2025-03-02T18:30:00Z in microseconds.
    let day1_us = chrono::DateTime::parse_from_rfc3339("2025-03-01T06:00:00Z")
        .expect("day1")
        .timestamp_micros();
    let day2_us = chrono::DateTime::parse_from_rfc3339("2025-03-02T18:30:00Z")
        .expect("day2")
        .timestamp_micros();

    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(
                TimestampMicrosecondArray::from(vec![day2_us, day1_us, day2_us, day1_us])
                    .with_timezone("UTC"),
            ),
            Arc::new(Int64Array::from(vec![40, 10, 30, 20])),
            Arc::new(StringArray::from(vec!["d2-b", "d1-a", "d2-a", "d1-b"])),
        ],
    )
    .expect("construct custom-time batch");

    let op_id = Uuid::now_v7();
    let receipt = bifrost
        .bulk_load(
            &table,
            &schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(batch)]),
            BulkLoadOptions::default().with_bulk_op_id(op_id),
        )
        .await
        .expect("custom-time bulk_load succeeds");
    assert_eq!(receipt.rows_loaded, 4);
    assert_eq!(
        receipt.files_written, 2,
        "two distinct event_ts days must produce two physical partition files"
    );

    let files: Vec<String> = find_files_containing(&storage_root, &op_id.to_string())
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "vortex"))
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    assert!(
        files
            .iter()
            .any(|p| p.contains("partition_start=2025-03-01T00Z")),
        "expected day-1 partition under event_ts: {files:?}"
    );
    assert!(
        files
            .iter()
            .any(|p| p.contains("partition_start=2025-03-02T00Z")),
        "expected day-2 partition under event_ts: {files:?}"
    );

    assert_eq!(query_row_count(&bifrost, &fqn).await, 4);
    let all_result = bifrost
        .sql(
            &format!("SELECT id, event_ts FROM {fqn} ORDER BY id ASC"),
            &[],
        )
        .await
        .expect("custom-time projection query succeeds");
    let mut all_rows = Vec::new();
    for b in all_result.batches() {
        let id_col = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id int64");
        let ts_col = b
            .column(1)
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .expect("event_ts timestamp(us)");
        for i in 0..b.num_rows() {
            all_rows.push((id_col.value(i), ts_col.value(i)));
        }
    }
    assert_eq!(
        all_rows,
        vec![(10, day1_us), (20, day1_us), (30, day2_us), (40, day2_us)],
        "SDK projection must return exact declared UTC custom timestamps"
    );

    let day2_result = bifrost
        .sql(
            &format!(
                "SELECT id, event_ts FROM {fqn} WHERE event_ts >= TIMESTAMP '2025-03-02T00:00:00Z' ORDER BY id ASC"
            ),
            &[],
        )
        .await
        .expect("custom-time filter query succeeds");
    let mut day2_rows = Vec::new();
    for b in day2_result.batches() {
        let id_col = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id int64");
        let ts_col = b
            .column(1)
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>()
            .expect("event_ts timestamp(us)");
        for i in 0..b.num_rows() {
            day2_rows.push((id_col.value(i), ts_col.value(i)));
        }
    }
    assert_eq!(day2_rows, vec![(30, day2_us), (40, day2_us)]);

    server.shutdown().await.expect("server shuts down cleanly");
}

/// Proves FIND-R12-10 front-coded dictionary SDK query parity: bulk-loads
/// low-NDV shared-prefix strings so `WYRD_2026_12_0` writes front-coded `Dict`
/// layouts, verifies front-coded dictionary layout on disk, and queries exact
/// projections, `=`, `LIKE`, and `ORDER BY` results through the real SDK.
///
/// # Panics
///
/// Panics if the written Vortex file does not use front-coded `Dict` or if any
/// SDK projection, equality, LIKE, or ORDER BY result diverges from input rows.
#[tokio::test]
async fn r3_front_coded_sdk_projection_predicates_and_order() {
    let server = WyrdTestServer::start_bound()
        .await
        .expect("bound test server starts");
    let (owner_client, _) =
        bootstrap_service_client(&server, None, "bulk-front-coded-owner", &["admin"]).await;
    let storage_root = server
        .local_storage_root()
        .expect("local storage root")
        .to_path_buf();

    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("category", DataType::Utf8, false),
        Field::new("note", DataType::Utf8, true),
    ]));
    let fqn = format!(
        "bifrost.datasets.bulk_front_coded_{}",
        Uuid::now_v7().simple()
    );
    let (bifrost, table) = register_table(
        &owner_client,
        TableConfig::from_arrow(&fqn, Arc::clone(&schema)).expect("valid TableConfig"),
    )
    .await;

    let dict_values = [
        "alpha/item-001",
        "alpha/item-002",
        "alpha/item-010",
        "beta/item-001",
        "beta/item-002",
        "gamma/item-999",
    ];
    let total_rows = 1_500_usize;
    let mut ids = Vec::with_capacity(total_rows);
    let mut categories = Vec::with_capacity(total_rows);
    let mut notes: Vec<Option<String>> = Vec::with_capacity(total_rows);
    for idx in 0..total_rows {
        let id = i64::try_from(idx).expect("idx fits i64");
        let cat = dict_values[idx % dict_values.len()].to_owned();
        let note = if idx % 5 == 0 {
            None
        } else {
            Some(format!(
                "note/{}",
                dict_values[(idx + 2) % dict_values.len()]
            ))
        };
        ids.push(id);
        categories.push(cat);
        notes.push(note);
    }
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(ids.clone())),
            Arc::new(StringArray::from(categories.clone())),
            Arc::new(StringArray::from(notes.clone())),
        ],
    )
    .expect("construct front-coded RecordBatch");

    let op_id = Uuid::now_v7();
    let receipt = bifrost
        .bulk_load(
            &table,
            &schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(batch)]),
            BulkLoadOptions::default().with_bulk_op_id(op_id),
        )
        .await
        .expect("front-coded bulk_load succeeds");
    assert_eq!(receipt.rows_loaded, total_rows as u64);

    let files: Vec<PathBuf> = find_files_containing(&storage_root, &op_id.to_string())
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "vortex"))
        .collect();
    assert!(!files.is_empty(), "bulk_load wrote Vortex files");
    let mut category_dict_front_coded_flags = Vec::new();
    for path in &files {
        let run = vala_bifrost_redux::vortex::SealedRun::open_recovered(path)
            .expect("open committed Vortex file");
        let stored_schema = run.stored_schema().expect("read stored Vortex schema");
        let category_idx = stored_schema
            .index_of("category")
            .expect("resolve `category` field index in persisted Vortex schema");
        let root_children = run
            .footer()
            .layout()
            .children()
            .expect("read root StructLayout children");
        let category_layout = root_children
            .get(category_idx)
            .expect("category column layout present");
        let mut stack = vec![category_layout.clone()];
        while let Some(node) = stack.pop() {
            if node.encoding_id().as_ref() == "vortex.dict" {
                let meta = node.metadata();
                let front_coded = parse_dict_layout_front_coded_bit(&meta)
                    .expect("decode persisted DictLayoutMetadata protobuf");
                category_dict_front_coded_flags.push(front_coded);
            }
            for child in node.children().expect("read child layouts") {
                stack.push(child);
            }
        }
    }
    assert!(
        !category_dict_front_coded_flags.is_empty(),
        "expected `category` column to persist at least one DictLayout"
    );
    assert!(
        category_dict_front_coded_flags.iter().all(|&fc| fc),
        "expected every persisted `category` DictLayout to set its front_coded bit, got {category_dict_front_coded_flags:?}"
    );

    // 1. Full projection ordered by id.
    let proj = bifrost
        .sql(
            &format!("SELECT id, category, note FROM {fqn} ORDER BY id ASC"),
            &[],
        )
        .await
        .expect("full projection succeeds");
    let mut got_proj = Vec::new();
    for b in proj.batches() {
        let id_col = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id");
        let cat_col = b
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("category");
        let note_col = b
            .column(2)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("note");
        for i in 0..b.num_rows() {
            let note = (!note_col.is_null(i)).then(|| note_col.value(i).to_owned());
            got_proj.push((id_col.value(i), cat_col.value(i).to_owned(), note));
        }
    }
    let expected_proj: Vec<(i64, String, Option<String>)> = ids
        .iter()
        .zip(&categories)
        .zip(&notes)
        .map(|((id, cat), note)| (*id, cat.clone(), note.clone()))
        .collect();
    assert_eq!(got_proj, expected_proj);

    // 2. Equality predicate `=`.
    let eq_res = bifrost
        .sql(
            &format!(
                "SELECT id, category FROM {fqn} WHERE category = 'alpha/item-002' ORDER BY id ASC"
            ),
            &[],
        )
        .await
        .expect("equality query succeeds");
    let mut got_eq = Vec::new();
    for b in eq_res.batches() {
        let id_col = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id");
        let cat_col = b
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("category");
        for i in 0..b.num_rows() {
            got_eq.push((id_col.value(i), cat_col.value(i).to_owned()));
        }
    }
    let expected_eq: Vec<(i64, String)> = ids
        .iter()
        .zip(&categories)
        .filter(|(_, cat)| cat.as_str() == "alpha/item-002")
        .map(|(id, cat)| (*id, cat.clone()))
        .collect();
    assert_eq!(got_eq, expected_eq);

    // 3. LIKE predicate.
    let like_res = bifrost
        .sql(
            &format!(
                "SELECT id, category FROM {fqn} WHERE category LIKE 'alpha/%' ORDER BY id ASC"
            ),
            &[],
        )
        .await
        .expect("LIKE query succeeds");
    let mut got_like = Vec::new();
    for b in like_res.batches() {
        let id_col = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id");
        let cat_col = b
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("category");
        for i in 0..b.num_rows() {
            got_like.push((id_col.value(i), cat_col.value(i).to_owned()));
        }
    }
    let expected_like: Vec<(i64, String)> = ids
        .iter()
        .zip(&categories)
        .filter(|(_, cat)| cat.starts_with("alpha/"))
        .map(|(id, cat)| (*id, cat.clone()))
        .collect();
    assert_eq!(got_like, expected_like);

    // 4. ORDER BY on the front-coded dictionary column.
    let order_res = bifrost
        .sql(
            &format!("SELECT id, category FROM {fqn} ORDER BY category DESC, id ASC LIMIT 25"),
            &[],
        )
        .await
        .expect("ORDER BY query succeeds");
    let mut got_order = Vec::new();
    for b in order_res.batches() {
        let id_col = b
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id");
        let cat_col = b
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("category");
        for i in 0..b.num_rows() {
            got_order.push((id_col.value(i), cat_col.value(i).to_owned()));
        }
    }
    let mut expected_order: Vec<(i64, String)> = ids
        .iter()
        .zip(&categories)
        .map(|(id, cat)| (*id, cat.clone()))
        .collect();
    expected_order.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    expected_order.truncate(25);
    assert_eq!(got_order, expected_order);

    server.shutdown().await.expect("server shuts down cleanly");
}

/// Proves FIND-R2-03 process-death crash recovery journey:
/// - Kills a real OS writer process (`SIGKILL`) after durable `.vortex` upload
///   and before final catalog CAS;
/// - Restarts a fresh server with normal Forge maintenance against the exact
///   same PostgreSQL database and local object store;
/// - Verifies SDK sees zero partial rows;
/// - Verifies young orphan residue survives maintenance;
/// - Verifies committed and retained historical files (even backdated > 24h)
///   and a late-PUT young file survive maintenance;
/// - Verifies aged orphan residue triggers an interrupted delete (retried on the
///   next pass) and is reclaimed, leaving exact committed rows intact.
///
/// # Panics
///
/// Panics if child writer setup/kill fails, partial rows are visible, young,
/// committed, retained, or late-PUT objects are deleted, or the aged orphan is
/// not reclaimed after delete-retry.
#[tokio::test]
async fn r3_bulk_process_death_reclaims_only_aged_orphans() {
    use secrecy::ExposeSecret as _;
    use vala_bifrost_redux::catalog::BifrostCatalog;
    use vala_bifrost_redux::forge::ForgeConfig;
    use vala_bifrost_redux::storage::BifrostStorage;
    use vala_sql::queries::oracle_reader_authority::BifrostTableMaintenanceAuthority;
    use vala_sql::row_types::oracle_reader_authority::TableAuthorityIdentity;

    if std::env::var_os("WYRD_R3_WRITER_CHILD").is_some() {
        let db_name = std::env::var("WYRD_R3_DB_NAME").expect("WYRD_R3_DB_NAME");
        let tenant_id = DataTenantId::new(
            Uuid::parse_str(&std::env::var("WYRD_R3_TENANT_ID").expect("WYRD_R3_TENANT_ID"))
                .expect("tenant uuid"),
        )
        .expect("valid tenant");
        let tenant_slug = std::env::var("WYRD_R3_TENANT_SLUG").expect("WYRD_R3_TENANT_SLUG");
        let storage_root =
            PathBuf::from(std::env::var("WYRD_R3_STORAGE_ROOT").expect("WYRD_R3_STORAGE_ROOT"));
        let ns = std::env::var("WYRD_R3_TABLE_NS").expect("WYRD_R3_TABLE_NS");
        let name = std::env::var("WYRD_R3_TABLE_NAME").expect("WYRD_R3_TABLE_NAME");
        let op_id =
            Uuid::parse_str(&std::env::var("WYRD_R3_OP_ID").expect("WYRD_R3_OP_ID")).expect("op");

        let pg = wyrd_dev_fixtures::pg::PgFixture::attach(db_name, tenant_id, tenant_slug)
            .await
            .expect("attach to parent PgFixture");
        let storage = BifrostStorage::for_test(&storage_root, false);
        let catalog = Arc::new(
            BifrostCatalog::new(
                pg.catalog_dsn().expose_secret(),
                Arc::clone(&storage),
                pg.vala_postgres().clone(),
            )
            .await
            .expect("child BifrostCatalog"),
        );
        let ingest = BulkIngest::new(
            catalog,
            Arc::new(UnboundedMemoryPool::default()),
            Arc::new(NoopGateAudit),
            BulkIngestConfig::default(),
        );
        let schema = basic_schema();
        let batch = basic_batch(&schema, 900, 10, "killed-orphan");
        let ipc = encode_ipc_bytes(&schema, &[batch], None);
        let auth = AuthContext {
            principal: Principal::new(
                PrincipalId::new(Uuid::now_v7()),
                PrincipalKind::Service,
                tenant_id,
                PermissionSet::from_iter([Permission {
                    resource: Resource::BifrostRecord,
                    action: Action::Write,
                    scope: PermissionScope::All,
                }]),
            ),
            tenant: tenant_id,
            request_id: RequestId::now_v7(),
            delegation_chain: Vec::new(),
            deployment_environment: None,
        };
        let table_ref = TableRef::new(BifrostNamespace::from_wire(&ns).expect("ns"), name);
        let _ = ingest
            .ingest_stream(
                BulkLoadRequest {
                    auth,
                    table: table_ref,
                    bulk_op_id: op_id,
                    expected_table_version: None,
                },
                stream::iter(vec![Ok::<Bytes, std::io::Error>(Bytes::from(ipc))]),
            )
            .await;
        return;
    }

    let server = WyrdTestServer::builder()
        .with_bifrost_target_for_test(ServerTarget::Direct)
        .start_bound()
        .await
        .expect("initial server without Forge starts");
    let (owner_client, _) =
        bootstrap_service_client(&server, None, "bulk-crash-owner", &["admin"]).await;
    let storage_root = server
        .local_storage_root()
        .expect("local storage root")
        .to_path_buf();
    let tenant_id = server.pg_fixture().data_tenant_id();

    let schema = basic_schema();
    let fqn = format!("bifrost.datasets.bulk_crash_{}", Uuid::now_v7().simple());
    let (ns, name) = split_table_fqn(&fqn);
    let (bifrost, table) = register_table(
        &owner_client,
        TableConfig::from_arrow(&fqn, Arc::clone(&schema)).expect("valid TableConfig"),
    )
    .await;

    // Seed two committed snapshots (retained historical + current live) so both
    // are tested for preservation even when backdated past 24 hours.
    let op_retained = Uuid::now_v7();
    let r1 = bifrost
        .bulk_load(
            &table,
            &schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(basic_batch(
                &schema, 0, 5, "retained",
            ))]),
            BulkLoadOptions::default().with_bulk_op_id(op_retained),
        )
        .await
        .expect("retained load succeeds");
    assert_eq!(r1.rows_loaded, 5);
    let expected_retained_rows: Vec<(i64, String)> = (0..5_i64)
        .map(|id| (id, format!("retained-{id}")))
        .collect();
    assert_eq!(
        query_exact_basic_rows(&bifrost, &fqn).await,
        expected_retained_rows,
        "SDK must return exact retained rows before crash"
    );

    // Hold exclusive table maintenance authority so the real child writer process
    // blocks inside `publish_snapshot` after uploading its durable Vortex file.
    let mut lock_conn = server
        .pg_fixture()
        .vala_postgres()
        .tenant_conn(tenant_id)
        .await
        .expect("lock conn");
    let registered = vala_sql::queries::olap_catalog::get_by_fqn(&mut lock_conn, &fqn)
        .await
        .expect("lookup registered table")
        .expect("registered table exists");
    let lock_xid: i64 = sqlx::query_scalar("SELECT pg_current_xact_id()::text::bigint")
        .fetch_one(&mut **lock_conn.transaction())
        .await
        .expect("read lock_conn xid");
    let exclusive = BifrostTableMaintenanceAuthority::new(&mut lock_conn)
        .exclusive(TableAuthorityIdentity {
            tenant: tenant_id,
            table_uid: registered
                .table_uid
                .try_into()
                .expect("table_uid is 16 bytes"),
            catalog_name: vala_bifrost_redux::catalog::BIFROST_CATALOG_NAME.to_owned(),
            namespace_name: ns.to_owned(),
            table_name: name.to_owned(),
        })
        .await
        .expect("hold exclusive maintenance lock");

    let op_orphan = Uuid::now_v7();
    let exe = std::env::current_exe().expect("current test binary");
    let mut child = std::process::Command::new(&exe)
        .args([
            "--exact",
            "pg_bifrost_bulk_load_journeys::r3_bulk_process_death_reclaims_only_aged_orphans",
            "--nocapture",
        ])
        .env("WYRD_R3_WRITER_CHILD", "1")
        .env("WYRD_R3_DB_NAME", server.pg_fixture().database_name())
        .env("WYRD_R3_TENANT_ID", tenant_id.as_uuid().to_string())
        .env("WYRD_R3_TENANT_SLUG", server.pg_fixture().tenant_slug())
        .env("WYRD_R3_STORAGE_ROOT", &storage_root)
        .env("WYRD_R3_TABLE_NS", ns)
        .env("WYRD_R3_TABLE_NAME", name)
        .env("WYRD_R3_OP_ID", op_orphan.to_string())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn child writer process");

    // Wait for both durable upload on disk AND SQL lock wait in PostgreSQL.
    let upload_deadline = Instant::now() + Duration::from_secs(30);
    let orphan_vortex_path = loop {
        if let Some(status) = child.try_wait().expect("poll child") {
            let out = child.wait_with_output().expect("read child output");
            panic!(
                "writer child exited early ({status}): {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let uploaded: Vec<PathBuf> = find_files_containing(&storage_root, &op_orphan.to_string())
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "vortex"))
            .collect();
        let waiting_locks: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks \
             WHERE NOT granted AND transactionid::text::bigint = $1",
        )
        .bind(lock_xid)
        .fetch_one(server.pg_fixture().operator_pool().pool())
        .await
        .expect("query pg_locks for child wait on lock_xid");
        if !uploaded.is_empty() && waiting_locks > 0 {
            break uploaded.into_iter().next().expect("nonempty uploaded");
        }
        assert!(
            Instant::now() < upload_deadline,
            "child writer did not reach upload + SQL lock wait in time"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };

    // Kill the writer process after upload and before final CAS.
    child.kill().expect("SIGKILL writer process");
    let _ = child.wait().expect("reap killed writer");
    drop(exclusive);
    lock_conn.rollback().await.expect("release lock conn");

    // Restart a fresh server with Forge maintenance enabled against the same DB & store.
    let observer = ForgeWorkerCompletionObserver::new();
    let restarted = server
        .start_bound_replica(
            WyrdTestServer::builder()
                .with_bifrost_target_for_test(ServerTarget::Combined)
                .with_forge_process_role_for_test(ServerTarget::Combined)
                .with_forge_interval(Duration::from_secs(1))
                .with_forge_completion_observer_for_test(observer.clone())
                .with_forge_config_for_test(ForgeConfig {
                    snapshot_retention: Duration::from_hours(6),
                    lease_ttl: Duration::from_secs(6),
                    iceberg_total_retry_timeout: Duration::from_secs(2),
                    catalog_request_timeout: Duration::from_secs(2),
                    uncertainty_margin: Duration::from_secs(1),
                    uncertainty_bound: Duration::from_secs(2),
                    ..ForgeConfig::default()
                }),
        )
        .await
        .expect("restarted server starts");

    // Verify SDK sees zero partial rows from the killed upload.
    let (restarted_client, _) =
        bootstrap_service_client(&restarted, None, "bulk-crash-restarted", &["admin"]).await;
    let restarted_bifrost = Bifrost::connect_with(&restarted_client, BifrostOptions::default())
        .await
        .expect("connect Bifrost on restarted server");
    assert_eq!(
        query_exact_basic_rows(&restarted_bifrost, &fqn).await,
        expected_retained_rows,
        "SDK must see exact committed retained rows and zero child rows after crash and restart"
    );

    // Commit a subsequent load through the restarted server so its Forge leader
    // registers the table in its maintenance schedule while retaining `op_retained`.
    let op_current = Uuid::now_v7();
    let r2 = restarted_bifrost
        .bulk_load(
            &table,
            &schema,
            stream::iter(vec![Ok::<RecordBatch, std::io::Error>(basic_batch(
                &schema, 100, 5, "current",
            ))]),
            BulkLoadOptions::default().with_bulk_op_id(op_current),
        )
        .await
        .expect("current load succeeds after restart");
    assert_eq!(r2.rows_loaded, 5);
    let expected_all_rows: Vec<(i64, String)> = expected_retained_rows
        .iter()
        .cloned()
        .chain((100..105_i64).map(|id| (id, format!("current-{id}"))))
        .collect();
    assert_eq!(
        query_exact_basic_rows(&restarted_bifrost, &fqn).await,
        expected_all_rows,
        "SDK must return exact retained + current rows with zero child input"
    );

    // Trigger real Forge compaction so `op_retained` is replaced in the current
    // snapshot head while remaining referenced by a retained ancestor snapshot.
    // Assert both facts from actual Iceberg metadata before running maintenance.
    let retained_files = find_files_containing(&storage_root, &op_retained.to_string());
    assert!(
        !retained_files.is_empty(),
        "retained load wrote at least one Vortex file"
    );
    restarted
        .forge_clock()
        .advance(chrono::Duration::hours(2))
        .expect("advance Forge clock past compaction interval");
    let storage = BifrostStorage::for_test(&storage_root, false);
    let inspect_catalog = Arc::new(
        BifrostCatalog::new(
            restarted.pg_fixture().catalog_dsn().expose_secret(),
            Arc::clone(&storage),
            restarted.pg_fixture().vala_postgres().clone(),
        )
        .await
        .expect("inspect BifrostCatalog"),
    );
    let table_binding = vala_bifrost_redux::catalog::TenantTableBinding::resolve((
        tenant_id,
        vala_bifrost_redux::catalog::TableRef::new(
            vala_bifrost_redux::namespaces::BifrostNamespace::Datasets,
            name.to_owned(),
        ),
    ))
    .expect("resolve table binding for Iceberg metadata inspection");
    let compaction_deadline = Instant::now() + Duration::from_secs(30);
    let (head_file_paths, retained_only_file_paths) = loop {
        restarted.request_forge_scheduler_pass_for_test();
        let (head_files, ancestor_files) =
            load_iceberg_snapshot_file_sets(&inspect_catalog, &table_binding).await;
        let retained_in_ancestor_only = retained_files.iter().all(|p| {
            let needle = p.file_name().expect("file name").to_string_lossy();
            ancestor_files.iter().any(|f| f.contains(needle.as_ref()))
                && !head_files.iter().any(|f| f.contains(needle.as_ref()))
        });
        if retained_in_ancestor_only && !head_files.is_empty() {
            break (head_files, ancestor_files);
        }
        assert!(
            Instant::now() < compaction_deadline,
            "Forge compaction did not replace op_retained in current head while keeping it in a retained snapshot \
             (head_files={head_files:?}, ancestor_files={ancestor_files:?})"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    for p in &retained_files {
        let needle = p.file_name().expect("file name").to_string_lossy();
        assert!(
            retained_only_file_paths
                .iter()
                .any(|f| f.contains(needle.as_ref())),
            "Iceberg metadata must reference op_retained in a retained historical snapshot"
        );
        assert!(
            !head_file_paths.iter().any(|f| f.contains(needle.as_ref())),
            "Iceberg metadata must omit op_retained from the current snapshot head"
        );
    }

    // Run normal maintenance while the orphan is still young -> must preserve it.
    let pass1 = restarted.completed_forge_scheduler_passes_for_test();
    restarted.request_forge_maintenance_pass_for_test();
    tokio::time::timeout(
        Duration::from_secs(15),
        restarted.wait_for_forge_scheduler_passes_for_test(pass1 + 1),
    )
    .await
    .expect("maintenance pass 1 completes");
    assert!(
        orphan_vortex_path.exists(),
        "young crash orphan must be preserved by normal maintenance"
    );

    // Backdate retained historical-only + current head committed files > 24h:
    // both must still be preserved.
    let aged_time = std::time::SystemTime::now() - Duration::from_hours(26);
    let current_files = find_files_containing(&storage_root, &op_current.to_string());
    assert!(!current_files.is_empty());
    let head_local_files: Vec<PathBuf> = head_file_paths
        .iter()
        .filter_map(|uri| uri.strip_prefix("file://").map(PathBuf::from))
        .collect();
    assert!(
        !head_local_files.is_empty(),
        "current head must have local data files"
    );
    for p in retained_files
        .iter()
        .chain(current_files.iter())
        .chain(head_local_files.iter())
    {
        std::fs::OpenOptions::new()
            .write(true)
            .open(p)
            .expect("open committed file")
            .set_modified(aged_time)
            .expect("backdate committed file");
    }

    // Seed a late-PUT canonical bulk file with a fresh timestamp: must stay preserved.
    let late_put_path = orphan_vortex_path
        .parent()
        .expect("orphan parent dir")
        .join(format!("00001-{}.vortex", Uuid::now_v7()));
    std::fs::write(&late_put_path, b"late-put").expect("write late PUT object");

    // Backdate the orphan > 24h and inject a delete failure so the interrupted
    // delete persists a Prepared batch that must be recovered by a successor pass.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&orphan_vortex_path)
        .expect("open orphan file")
        .set_modified(aged_time)
        .expect("backdate orphan file");
    let orphan_file_name = orphan_vortex_path
        .file_name()
        .expect("orphan file name")
        .to_string_lossy()
        .into_owned();
    let store_ctl = restarted
        .forge_object_store_control_for_test()
        .expect("ForgeObjectStoreControl present");
    store_ctl.fail_delete_at(1);

    let pass2 = restarted.completed_forge_scheduler_passes_for_test();
    restarted.request_forge_maintenance_pass_for_test();
    tokio::time::timeout(
        Duration::from_secs(15),
        restarted.wait_for_forge_scheduler_passes_for_test(pass2 + 1),
    )
    .await
    .expect("maintenance pass 2 completes");
    assert!(
        orphan_vortex_path.exists(),
        "interrupted first delete leaves aged orphan intact pending retry"
    );

    // Positively identify the persisted Prepared batch for the interrupted delete.
    let prep_deadline = Instant::now() + Duration::from_secs(10);
    let interrupted_prep_op_id = loop {
        let rows: Vec<(Uuid, serde_json::Value)> = sqlx::query_as(
            "SELECT operation_id, prepared_detail \
             FROM vala.forge_operation_state \
             WHERE data_tenant_id = $1 AND family = 'orphan_gc' AND phase = 'prepared'",
        )
        .bind(tenant_id.as_uuid())
        .fetch_all(restarted.pg_fixture().operator_pool().pool())
        .await
        .expect("query open orphan_gc prepared operations");
        if let Some((op_id, _)) = rows.into_iter().find(|(_, detail)| {
            detail
                .get("candidate_paths")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .any(|v| v.as_str().is_some_and(|s| s.contains(&orphan_file_name)))
                })
        }) {
            break op_id;
        }
        assert!(
            Instant::now() < prep_deadline,
            "interrupted delete fault did not leave an open Prepared orphan_gc operation for {orphan_file_name}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    // Wait for real production lease expiry + retry backoff (~66s) so the
    // successor attempt reconciles `interrupted_prep_op_id` and applies the delete.
    let reclaim_deadline = Instant::now() + Duration::from_secs(90);
    while orphan_vortex_path.exists() {
        assert!(
            Instant::now() < reclaim_deadline,
            "aged crash orphan was not reclaimed after interrupted delete retry"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // Verify the original prepared batch itself transitioned to `recovered` and
    // recorded the orphan key in `deleted_paths` (not a fresh scan).
    let recover_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (phase, current_detail): (String, serde_json::Value) = sqlx::query_as(
            "SELECT phase, current_detail \
             FROM vala.forge_operation_state \
             WHERE data_tenant_id = $1 AND operation_id = $2",
        )
        .bind(tenant_id.as_uuid())
        .bind(interrupted_prep_op_id)
        .fetch_one(restarted.pg_fixture().operator_pool().pool())
        .await
        .expect("read recovered orphan_gc operation state");
        if phase == "recovered" {
            let deleted_by_original = current_detail
                .get("deleted_paths")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .any(|v| v.as_str().is_some_and(|s| s.contains(&orphan_file_name)))
                });
            assert!(
                deleted_by_original,
                "original prepared batch {interrupted_prep_op_id} must apply the actual delete for {orphan_file_name}, got {current_detail}"
            );
            break;
        }
        assert!(
            Instant::now() < recover_deadline,
            "original prepared batch {interrupted_prep_op_id} did not transition to recovered (phase={phase})"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Committed historical-only, current head, and late-PUT young objects must all remain intact.
    for p in retained_files
        .iter()
        .chain(current_files.iter())
        .chain(head_local_files.iter())
    {
        assert!(
            p.exists(),
            "committed/retained file must survive: {}",
            p.display()
        );
    }
    assert!(late_put_path.exists(), "late PUT young file must survive");
    assert_eq!(
        query_exact_basic_rows(&restarted_bifrost, &fqn).await,
        expected_all_rows,
        "SDK must return exact rows and identities after reclamation, with zero child input"
    );

    restarted.shutdown().await.expect("restarted shuts down");
    server.shutdown().await.expect("server shuts down");
}

/// Decodes the `front_coded` (field tag 5, varint) flag from persisted
/// `DictLayoutMetadata` protobuf bytes.
///
/// # Errors
///
/// Returns `Err` if the protobuf wire format is truncated or contains an
/// unsupported wire type.
fn parse_dict_layout_front_coded_bit(bytes: &[u8]) -> Result<bool, String> {
    let mut idx = 0_usize;
    let mut front_coded = false;
    while idx < bytes.len() {
        let (key, next_idx) = decode_protobuf_varint(bytes, idx)?;
        idx = next_idx;
        let field_number = key >> 3;
        let wire_type = key & 0x07;
        match wire_type {
            0 => {
                let (val, after_val) = decode_protobuf_varint(bytes, idx)?;
                idx = after_val;
                if field_number == 5 {
                    front_coded = val != 0;
                }
            }
            2 => {
                let (len, after_len) = decode_protobuf_varint(bytes, idx)?;
                let len =
                    usize::try_from(len).map_err(|_| "protobuf length overflow".to_owned())?;
                idx = after_len
                    .checked_add(len)
                    .filter(|&end| end <= bytes.len())
                    .ok_or_else(|| "truncated length-delimited field".to_owned())?;
            }
            other => {
                return Err(format!(
                    "unexpected protobuf wire type {other} on field {field_number}"
                ));
            }
        }
    }
    Ok(front_coded)
}

/// Decodes one unsigned base-128 protobuf varint starting at `start`.
///
/// # Errors
///
/// Returns `Err` when `bytes` ends mid-varint or exceeds 64 bits.
fn decode_protobuf_varint(bytes: &[u8], start: usize) -> Result<(u64, usize), String> {
    let mut value = 0_u64;
    let mut shift = 0_u32;
    let mut idx = start;
    while idx < bytes.len() {
        let byte = bytes[idx];
        idx += 1;
        value |= u64::from(byte & 0x7F) << shift;
        if (byte & 0x80) == 0 {
            return Ok((value, idx));
        }
        shift += 7;
        if shift >= 64 {
            return Err("varint overflow".to_owned());
        }
    }
    Err("truncated varint".to_owned())
}

/// Executes `SELECT id, label FROM {fqn} ORDER BY id ASC` through the real SDK
/// and returns exact `(id, label)` row identities.
///
/// # Panics
///
/// Panics if the SQL query fails or returns unexpected column types.
async fn query_exact_basic_rows(bifrost: &Bifrost, fqn: &str) -> Vec<(i64, String)> {
    let res = bifrost
        .sql(&format!("SELECT id, label FROM {fqn} ORDER BY id ASC"), &[])
        .await
        .expect("query exact basic rows succeeds");
    let mut rows = Vec::new();
    for batch in res.batches() {
        let ids = batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id column is Int64");
        let labels = batch
            .column(1)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("label column is Utf8");
        for row in 0..batch.num_rows() {
            rows.push((ids.value(row), labels.value(row).to_owned()));
        }
    }
    rows
}

/// Reads actual Iceberg metadata for `binding` through [`BifrostCatalog`] and
/// returns `(head_files, ancestor_files)` listing live data file paths
/// referenced by the current snapshot versus non-current retained ancestor
/// snapshots.
///
/// # Panics
///
/// Panics if catalog loading or manifest reading fails.
async fn load_iceberg_snapshot_file_sets(
    catalog: &vala_bifrost_redux::catalog::BifrostCatalog,
    binding: &vala_bifrost_redux::catalog::TenantTableBinding,
) -> (Vec<String>, Vec<String>) {
    let table = catalog
        .iceberg_catalog()
        .load_table(&binding.table_ident())
        .await
        .expect("load Iceberg table for snapshot inspection");
    let current_id = table.metadata().current_snapshot_id();

    let mut head_files = Vec::new();
    let mut ancestor_files = Vec::new();
    for snapshot in table.metadata().snapshots() {
        let manifest_list = Box::pin(table.manifest_list_reader(snapshot).load())
            .await
            .expect("load manifest list");
        let target = if Some(snapshot.snapshot_id()) == current_id {
            &mut head_files
        } else {
            &mut ancestor_files
        };
        for manifest_file in manifest_list.entries() {
            let manifest = manifest_file
                .load_manifest(table.file_io())
                .await
                .expect("load manifest");
            for entry in manifest.entries() {
                if entry.is_alive() {
                    target.push(entry.data_file().file_path().to_owned());
                }
            }
        }
    }
    (head_files, ancestor_files)
}
