//! Shared Scribe journey helpers reused across ordinary and benchmark-feature
//! Scribe integration targets.

use std::sync::Arc;

use arrow::array::{ArrayRef, AsArray as _, Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use bifrost_oracle::namespaces::BifrostNamespace;
use secrecy::SecretString;
use uuid::Uuid;
use wyrd_spec::DataTenantId;

use crate::WyrdTestServer;
use crate::bifrost::write::RawIngest;

/// Builds a unique table name for one case.
#[must_use]
pub fn unique_table(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::now_v7().simple())
}

/// Mints one new service principal in `tenant` and returns its API key.
///
/// The principal pair is part of a batch's identity, so a case that resends an
/// acknowledged batch builds every client from one key with [`endpoint_client`].
///
/// # Panics
///
/// Panics when the service cannot be bootstrapped or returns no API key.
pub async fn tenant_key(server: &WyrdTestServer, tenant: DataTenantId) -> SecretString {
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
/// # Panics
///
/// Panics when `server` has no bound gRPC or HTTP URL or the client
/// configuration is refused.
#[must_use]
pub fn endpoint_client(server: &WyrdTestServer, api_key: &SecretString) -> wyrd_client::WyrdClient {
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

/// Encodes one batch as the native Arrow IPC stream public ingest accepts.
///
/// # Panics
///
/// Panics when the Arrow IPC stream writer fails.
#[must_use]
pub fn encode_ipc(batch: &RecordBatch) -> Vec<u8> {
    let mut ipc = Vec::new();
    let mut writer = arrow::ipc::writer::StreamWriter::try_new(&mut ipc, batch.schema().as_ref())
        .expect("IPC writer");
    writer.write(batch).expect("IPC batch");
    writer.finish().expect("IPC terminal");
    ipc
}

/// Appends one caller-built batch through public gRPC ingest.
///
/// # Errors
///
/// Returns the stable Wyrd error the public ingest route produced.
///
/// # Panics
///
/// Panics when the public ingest transport cannot connect or the batch
/// cannot be IPC-encoded.
pub async fn append_batch(
    client: &wyrd_client::WyrdClient,
    table: &str,
    batch_id: Uuid,
    batch: &RecordBatch,
) -> Result<(), wyrd_spec::error::WyrdError> {
    RawIngest::connect(client)
        .await
        .expect("public ingest transport connects")
        .insert(table, batch_id, encode_ipc(batch))
        .await
        .map(|_request_id| ())
}

/// Returns total published hot rows for `table_name`.
///
/// # Panics
///
/// Panics when published hot files cannot be inspected.
pub async fn published_rows(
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

/// Builds one ingest batch of `value` ids and their Variant `v` documents.
///
/// # Panics
///
/// Panics when a document is not JSON or the batch cannot be assembled.
#[must_use]
pub fn variant_batch(rows: &[(i64, &str)]) -> RecordBatch {
    let json: ArrayRef = Arc::new(StringArray::from(
        rows.iter().map(|(_, json)| *json).collect::<Vec<_>>(),
    ));
    let variant: ArrayRef = parquet_variant_compute::json_to_variant(&json)
        .expect("documents are JSON")
        .into();
    let variant = arrow::compute::cast(&variant, &wyrd_types::variant::variant_storage_type())
        .expect("Variant storage casts to the registered shape");
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("value", DataType::Int64, false),
            wyrd_types::variant::variant_field("v", true),
        ])),
        vec![
            Arc::new(Int64Array::from(
                rows.iter().map(|(value, _)| *value).collect::<Vec<_>>(),
            )),
            variant,
        ],
    )
    .expect("variant ingest batch")
}

/// Forty `(value, document)` rows from `first` mixing typed, mistyped, null,
/// list, nested, and missing Variant keys.
#[must_use]
pub fn variant_cohort(first: i64) -> Vec<(i64, String)> {
    (first..first + 40)
        .map(|value| {
            let document = match value % 4 {
                0 => format!(r#"{{"a":{value},"b":"s{value}"}}"#),
                1 => format!(r#"{{"a":{value},"c":[1,{value}]}}"#),
                2 => format!(r#"{{"a":"text{value}","b":null}}"#),
                _ => format!(r#"{{"a":{value},"d":{{"e":{value}}}}}"#),
            };
            (value, document)
        })
        .collect()
}

/// Appends `(value, json)` Variant rows into `table` via public gRPC ingest.
///
/// # Panics
///
/// Panics when the append is refused.
pub async fn append_documents(
    client: &wyrd_client::WyrdClient,
    table: &str,
    rows: &[(i64, String)],
) {
    let borrowed: Vec<(i64, &str)> = rows
        .iter()
        .map(|(value, json)| (*value, json.as_str()))
        .collect();
    append_batch(client, table, Uuid::now_v7(), &variant_batch(&borrowed))
        .await
        .expect("the Variant append is acknowledged");
}

/// Reads every `(value, to_json(v))` pair of `table` through the public query route.
///
/// # Panics
///
/// Panics when the query fails or does not settle successfully.
pub async fn read_documents(client: &wyrd_client::WyrdClient, table: &str) -> Vec<(i64, String)> {
    let sql = format!("SELECT value, to_json(v) AS v FROM {table} ORDER BY value");
    let mut stream = wyrd_client::Bifrost::query_only(client)
        .query(&wyrd_spec::vala::api::BifrostQueryRequest {
            sql: sql.clone(),
            deadline_ms: Some(120_000),
            params: Vec::new(),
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
            .column(0)
            .as_primitive::<arrow::datatypes::Int64Type>();
        let documents =
            arrow::compute::cast(batch.column(1), &DataType::Utf8).expect("to_json renders text");
        let documents = documents.as_string::<i32>();
        rows.extend(
            (0..batch.num_rows()).map(|row| (values.value(row), documents.value(row).to_owned())),
        );
    }
    assert_eq!(
        stream.terminal().map(|terminal| terminal.outcome),
        Some(wyrd_spec::vala::api::QueryTerminalOutcome::Success),
        "an authority read of `{sql}` must see every source"
    );
    rows
}
