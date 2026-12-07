//! Atomic synchronous bulk load over streaming Arrow IPC.
//!
//! [`BulkLoadOptions`] configures one `POST /v1/bifrost/tables/{namespace}/{name}/bulk-load`
//! request, and [`execute_bulk_load`] streams [`RecordBatch`]es incrementally as
//! an Arrow IPC stream without buffering the full dataset in memory.

use arrow::datatypes::SchemaRef;
use arrow::ipc::CompressionType;
use arrow::ipc::writer::{IpcWriteOptions, StreamWriter};
use arrow::record_batch::RecordBatch;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use reqwest::Method;
use reqwest::header::{CONNECTION, CONTENT_TYPE, HeaderName, HeaderValue};
use uuid::Uuid;
use wyrd_spec::error::WyrdError;
use wyrd_spec::vala::api::{BifrostTableName, BulkLoadReceipt};
use wyrd_spec::vala::ids::TableVersion;

use crate::WyrdClient;
use crate::bifrost::table::split_fqn;

/// Media type of an Arrow IPC stream uploaded to the bulk-load endpoint.
const ARROW_STREAM_CONTENT_TYPE: &str = "application/vnd.apache.arrow.stream";

/// Lowercase header name for the caller's idempotency identifier.
const HEADER_IDEMPOTENCY_KEY: &str = "idempotency-key";

/// Options for one [`crate::bifrost::Bifrost::bulk_load`] request.
///
/// Defaults to an auto-generated UUIDv7 `bulk_op_id`, no pinned
/// `expected_table_version`, and [`CompressionType::LZ4_FRAME`] body
/// compression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkLoadOptions {
    /// Caller-supplied idempotency identifier sent as `Idempotency-Key` and
    /// bound to the committed Iceberg snapshot; generated via [`Uuid::now_v7`]
    /// when `None`.
    pub bulk_op_id: Option<Uuid>,
    /// Optional expected table definition version; the server rejects the load
    /// with HTTP 409 when the table's current version differs.
    pub expected_table_version: Option<TableVersion>,
    /// Arrow IPC frame compression applied while streaming batches, or `None`
    /// for uncompressed frames.
    pub compression: Option<CompressionType>,
}

impl Default for BulkLoadOptions {
    fn default() -> Self {
        Self {
            bulk_op_id: None,
            expected_table_version: None,
            compression: Some(CompressionType::LZ4_FRAME),
        }
    }
}

impl BulkLoadOptions {
    /// Sets the caller-supplied idempotency identifier bound to the committed
    /// Iceberg snapshot.
    ///
    /// # Arguments
    /// * `bulk_op_id` - Stable UUID sent as `Idempotency-Key`.
    #[must_use]
    pub const fn with_bulk_op_id(mut self, bulk_op_id: Uuid) -> Self {
        self.bulk_op_id = Some(bulk_op_id);
        self
    }

    /// Pins the expected table definition version; the server rejects the load
    /// with HTTP 409 when the table's current version differs.
    ///
    /// # Arguments
    /// * `expected_table_version` - Table version observed by the caller.
    #[must_use]
    pub const fn with_expected_table_version(
        mut self,
        expected_table_version: TableVersion,
    ) -> Self {
        self.expected_table_version = Some(expected_table_version);
        self
    }

    /// Sets the Arrow IPC compression applied while streaming batches, or
    /// `None` for uncompressed frames.
    ///
    /// # Arguments
    /// * `compression` - Compression codec, or `None` to disable compression.
    #[must_use]
    pub const fn with_compression(mut self, compression: Option<CompressionType>) -> Self {
        self.compression = compression;
        self
    }
}

/// Encodes a stream of Arrow [`RecordBatch`]es into an incremental stream of
/// Arrow IPC byte chunks.
///
/// The IPC schema header is written during setup so schema or compression
/// errors surface before any HTTP request is dispatched. Each subsequent batch
/// is encoded and drained into its own [`Bytes`] chunk immediately, followed
/// by the EOS trailer on completion, keeping memory bounded to one batch at a
/// time.
///
/// # Arguments
/// * `schema` - Arrow schema written in the leading IPC schema message.
/// * `batches` - Asynchronous stream of batches to encode.
/// * `compression` - Optional Arrow IPC frame compression codec.
///
/// # Errors
/// Returns [`WyrdError::Validation`] if `compression` or `schema` cannot
/// initialize an Arrow IPC [`StreamWriter`]. Errors yielded by `batches` or
/// during per-batch encoding are propagated as [`std::io::Error`] items on the
/// returned stream.
pub(crate) fn encode_ipc_stream<S, E>(
    schema: &SchemaRef,
    batches: S,
    compression: Option<CompressionType>,
) -> Result<impl Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static, WyrdError>
where
    S: Stream<Item = Result<RecordBatch, E>> + Send + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    let ipc_options = IpcWriteOptions::default()
        .try_with_compression(compression)
        .map_err(|err| WyrdError::Validation {
            message: format!("failed to configure Arrow IPC compression: {err}"),
            details: serde_json::json!({}),
        })?;
    let mut writer = StreamWriter::try_new_with_options(Vec::new(), schema.as_ref(), ipc_options)
        .map_err(|err| WyrdError::Validation {
        message: format!("failed to initialize Arrow IPC stream writer: {err}"),
        details: serde_json::json!({}),
    })?;

    Ok(async_stream::try_stream! {
        let header = std::mem::take(writer.get_mut());
        if !header.is_empty() {
            yield Bytes::from(header);
        }

        let mut batches = std::pin::pin!(batches);
        while let Some(batch_result) = batches.next().await {
            let batch = batch_result.map_err(|err| {
                std::io::Error::other(format!("bulk load batch stream error: {err}"))
            })?;
            writer.write(&batch).map_err(|err| {
                std::io::Error::other(format!("failed to encode Arrow IPC batch: {err}"))
            })?;
            let chunk = std::mem::take(writer.get_mut());
            if !chunk.is_empty() {
                yield Bytes::from(chunk);
            }
        }

        writer.finish().map_err(|err| {
            std::io::Error::other(format!("failed to finish Arrow IPC stream: {err}"))
        })?;
        let trailer = std::mem::take(writer.get_mut());
        if !trailer.is_empty() {
            yield Bytes::from(trailer);
        }
    })
}

/// Streams `batches` to `POST /v1/bifrost/tables/{namespace}/{name}/bulk-load`
/// and decodes the committed [`BulkLoadReceipt`].
///
/// # Arguments
/// * `client` - Authenticated [`WyrdClient`] whose HTTP transport sends the stream.
/// * `table` - Target `<namespace>.<name>` table identifier.
/// * `schema` - Arrow schema matching the batches in `batches`.
/// * `batches` - Asynchronous stream of batches uploaded incrementally.
/// * `options` - Idempotency key, optional expected table version, and compression.
///
/// # Errors
/// Returns a stable [`WyrdError`] if `table` is not `<namespace>.<name>`, the
/// Arrow IPC writer cannot be initialized, the HTTP request fails or returns a
/// non-`2xx` problem response, or the response JSON cannot be decoded into a
/// [`BulkLoadReceipt`].
pub(crate) async fn execute_bulk_load<S, E>(
    client: &WyrdClient,
    table: &BifrostTableName,
    schema: &SchemaRef,
    batches: S,
    options: BulkLoadOptions,
) -> Result<BulkLoadReceipt, WyrdError>
where
    S: Stream<Item = Result<RecordBatch, E>> + Send + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    let (namespace, name) = split_fqn(table.as_str()).map_err(WyrdError::from)?;
    let encoded_ns = urlencoding::encode(&namespace);
    let encoded_name = urlencoding::encode(&name);
    let path = match options.expected_table_version {
        Some(version) => format!(
            "/v1/bifrost/tables/{encoded_ns}/{encoded_name}/bulk-load?expected_table_version={version}"
        ),
        None => format!("/v1/bifrost/tables/{encoded_ns}/{encoded_name}/bulk-load"),
    };

    let bulk_op_id = options.bulk_op_id.unwrap_or_else(Uuid::now_v7);
    let idempotency_value =
        HeaderValue::from_str(&bulk_op_id.to_string()).map_err(|err| WyrdError::Internal {
            message: format!("failed to format idempotency key header: {err}"),
            details: serde_json::json!({}),
        })?;
    let headers = [
        (
            CONTENT_TYPE,
            HeaderValue::from_static(ARROW_STREAM_CONTENT_TYPE),
        ),
        (
            HeaderName::from_static(HEADER_IDEMPOTENCY_KEY),
            idempotency_value,
        ),
        (CONNECTION, HeaderValue::from_static("close")),
    ];

    let ipc_stream = encode_ipc_stream(schema, batches, options.compression)?;
    let body = reqwest::Body::wrap_stream(ipc_stream);

    let response = client
        .http
        .request_stream_with_headers(Method::POST, &path, &headers, body)
        .await?;

    response
        .json::<BulkLoadReceipt>()
        .await
        .map_err(|err| WyrdError::Internal {
            message: format!("failed to decode bulk load receipt: {err}"),
            details: serde_json::json!({}),
        })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;

    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
    use arrow::ipc::CompressionType;
    use arrow::ipc::reader::StreamReader;
    use arrow::record_batch::RecordBatch;
    use futures_util::{StreamExt, stream};
    use uuid::Uuid;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use wyrd_queue::{MockSink, QueueConfig};
    use wyrd_spec::vala::api::{BifrostTableName, BulkLoadReceipt};
    use wyrd_spec::vala::ids::TableVersion;

    use super::{BulkLoadOptions, encode_ipc_stream};
    use crate::WyrdClient;
    use crate::bifrost::Bifrost;
    use crate::config::{ClientConfig, TokenCacheMode};
    use crate::transport::HttpConfig;

    /// Returns a two-column Arrow schema (`id: Int64`, `label: Utf8`) used by
    /// bulk-load client unit tests.
    fn sample_schema() -> SchemaRef {
        Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("label", DataType::Utf8, false),
        ]))
    }

    /// Builds a deterministic `RecordBatch` matching `schema` with `count` rows
    /// starting at `start`.
    ///
    /// # Panics
    ///
    /// Panics if `schema` does not match `(Int64, Utf8)`.
    fn sample_batch(schema: &SchemaRef, start: i64, count: i64) -> RecordBatch {
        let ids: Vec<i64> = (start..start + count).collect();
        let labels: Vec<String> = ids.iter().map(|id| format!("row-{id}")).collect();
        RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(Int64Array::from(ids)),
                Arc::new(StringArray::from(labels)),
            ],
        )
        .expect("sample batch builds")
    }

    /// Decodes a complete Arrow IPC byte stream into its schema and batches.
    ///
    /// # Panics
    ///
    /// Panics if `bytes` is not a valid Arrow IPC stream.
    fn decode_ipc_batches(bytes: &[u8]) -> (SchemaRef, Vec<RecordBatch>) {
        let reader = StreamReader::try_new(Cursor::new(bytes), None).expect("valid IPC stream");
        let schema = reader.schema();
        let batches = reader
            .map(|batch| batch.expect("valid IPC batch"))
            .collect();
        (schema, batches)
    }

    /// Constructs a [`Bifrost`] handle pointing at `server_uri` with a mock
    /// Scribe sink for HTTP-level unit tests.
    ///
    /// # Panics
    ///
    /// Panics if `WyrdClient::with_config` rejects the test configuration.
    fn test_bifrost(server_uri: &str) -> Bifrost {
        let client = WyrdClient::with_config(ClientConfig {
            http: HttpConfig {
                base_url: server_uri.to_owned(),
                ..HttpConfig::default()
            },
            credential: Some("test-bearer-token".to_owned().into()),
            token_cache: TokenCacheMode::InMemory,
            ..ClientConfig::default()
        })
        .expect("client builds");
        Bifrost::from_sink(
            &client,
            None,
            Arc::new(MockSink::new()),
            QueueConfig::default(),
        )
    }

    /// `BulkLoadOptions::default` enables LZ4 frame compression and leaves
    /// `bulk_op_id` and `expected_table_version` unset, while builder helpers
    /// override each field cleanly.
    ///
    /// # Panics
    ///
    /// Panics if any default or builder assertion fails.
    #[test]
    fn bulk_load_options_defaults_and_builders() {
        let defaults = BulkLoadOptions::default();
        assert_eq!(defaults.bulk_op_id, None);
        assert_eq!(defaults.expected_table_version, None);
        assert_eq!(defaults.compression, Some(CompressionType::LZ4_FRAME));

        let op_id = Uuid::now_v7();
        let version = TableVersion::new(3).expect("valid version");
        let custom = BulkLoadOptions::default()
            .with_bulk_op_id(op_id)
            .with_expected_table_version(version)
            .with_compression(None);
        assert_eq!(custom.bulk_op_id, Some(op_id));
        assert_eq!(custom.expected_table_version, Some(version));
        assert_eq!(custom.compression, None);
    }

    /// Incremental Arrow IPC streaming with LZ4 compression yields separate
    /// chunks for the schema header, each batch, and the EOS trailer, and
    /// decodes back to the exact input batches.
    ///
    /// # Panics
    ///
    /// Panics if encoding, decoding, or chunking assertions fail.
    #[tokio::test]
    async fn encode_ipc_stream_lz4_streams_incrementally_and_round_trips() {
        let schema = sample_schema();
        let batch_a = sample_batch(&schema, 0, 3);
        let batch_b = sample_batch(&schema, 3, 2);
        let input = stream::iter(vec![
            Ok::<RecordBatch, std::io::Error>(batch_a.clone()),
            Ok(batch_b.clone()),
        ]);

        let ipc_stream =
            encode_ipc_stream(&schema, input, Some(CompressionType::LZ4_FRAME)).expect("stream");
        let chunks: Vec<bytes::Bytes> = ipc_stream
            .map(|item| item.expect("chunk encodes"))
            .collect()
            .await;

        assert!(
            chunks.len() >= 4,
            "expected header + 2 batches + trailer chunks, got {}",
            chunks.len()
        );
        let combined: Vec<u8> = chunks.iter().flat_map(|c| c.iter().copied()).collect();
        let (decoded_schema, decoded_batches) = decode_ipc_batches(&combined);
        assert_eq!(decoded_schema, schema);
        assert_eq!(decoded_batches, vec![batch_a, batch_b]);
    }

    /// Incremental Arrow IPC streaming without compression (`None`) yields
    /// multiple chunks and decodes back to the exact input batches.
    ///
    /// # Panics
    ///
    /// Panics if encoding, decoding, or chunking assertions fail.
    #[tokio::test]
    async fn encode_ipc_stream_uncompressed_round_trips() {
        let schema = sample_schema();
        let batch = sample_batch(&schema, 10, 4);
        let input = stream::iter(vec![Ok::<RecordBatch, std::io::Error>(batch.clone())]);

        let ipc_stream = encode_ipc_stream(&schema, input, None).expect("stream");
        let chunks: Vec<bytes::Bytes> = ipc_stream
            .map(|item| item.expect("chunk encodes"))
            .collect()
            .await;

        assert!(
            chunks.len() >= 3,
            "expected header + 1 batch + trailer chunks, got {}",
            chunks.len()
        );
        let combined: Vec<u8> = chunks.iter().flat_map(|c| c.iter().copied()).collect();
        let (decoded_schema, decoded_batches) = decode_ipc_batches(&combined);
        assert_eq!(decoded_schema, schema);
        assert_eq!(decoded_batches, vec![batch]);
    }

    /// An empty batch stream emits a valid zero-batch Arrow IPC stream
    /// carrying the declared schema.
    ///
    /// # Panics
    ///
    /// Panics if encoding or decoding assertions fail.
    #[tokio::test]
    async fn encode_ipc_stream_empty_stream_decodes_zero_batches() {
        let schema = sample_schema();
        let input = stream::iter(Vec::<Result<RecordBatch, std::io::Error>>::new());

        let ipc_stream =
            encode_ipc_stream(&schema, input, Some(CompressionType::LZ4_FRAME)).expect("stream");
        let combined: Vec<u8> = ipc_stream
            .map(|item| item.expect("chunk encodes"))
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .flat_map(|c| c.to_vec())
            .collect();

        let (decoded_schema, decoded_batches) = decode_ipc_batches(&combined);
        assert_eq!(decoded_schema, schema);
        assert!(decoded_batches.is_empty());
    }

    /// An error yielded by the caller's batch stream propagates immediately as
    /// a stream error instead of silently truncating the IPC stream.
    ///
    /// # Panics
    ///
    /// Panics if the input stream error is not propagated.
    #[tokio::test]
    async fn encode_ipc_stream_propagates_input_stream_error() {
        let schema = sample_schema();
        let batch = sample_batch(&schema, 0, 2);
        let input = stream::iter(vec![
            Ok(batch),
            Err(std::io::Error::other("upstream producer failed")),
        ]);

        let ipc_stream =
            encode_ipc_stream(&schema, input, Some(CompressionType::LZ4_FRAME)).expect("stream");
        let results: Vec<Result<bytes::Bytes, std::io::Error>> = ipc_stream.collect().await;

        let err = results
            .into_iter()
            .find_map(Result::err)
            .expect("input error must propagate");
        assert!(
            err.to_string().contains("upstream producer failed"),
            "unexpected error: {err}"
        );
    }

    /// `Bifrost::bulk_load` posts an Arrow IPC stream with `Content-Type`,
    /// `Idempotency-Key`, percent-encoded table path, optional
    /// `expected_table_version` query parameter, and deserializes the
    /// `BulkLoadReceipt`.
    ///
    /// # Panics
    ///
    /// Panics if the mock HTTP exchange or decoded Arrow IPC payload diverges
    /// from expectations.
    #[tokio::test]
    async fn bulk_load_sends_arrow_stream_headers_and_decodes_receipt() {
        let server = MockServer::start().await;
        let bulk_op_id = Uuid::now_v7();
        let version = TableVersion::new(2).expect("valid version");
        let expected_receipt = BulkLoadReceipt {
            bulk_op_id,
            snapshot_id: 42,
            table_version: version,
            rows_loaded: 5,
            files_written: 1,
            bytes_written: 1024,
        };

        Mock::given(method("POST"))
            .and(path("/v1/bifrost/tables/ns.sub/events/bulk-load"))
            .and(query_param("expected_table_version", "2"))
            .and(header(
                "content-type",
                "application/vnd.apache.arrow.stream",
            ))
            .and(header("idempotency-key", bulk_op_id.to_string().as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(&expected_receipt))
            .expect(1)
            .mount(&server)
            .await;

        let bifrost = test_bifrost(&server.uri());
        let schema = sample_schema();
        let batch_a = sample_batch(&schema, 0, 3);
        let batch_b = sample_batch(&schema, 3, 2);
        let batches = stream::iter(vec![
            Ok::<RecordBatch, std::io::Error>(batch_a.clone()),
            Ok(batch_b.clone()),
        ]);

        let receipt = bifrost
            .bulk_load(
                &BifrostTableName::new("ns.sub.events"),
                &schema,
                batches,
                BulkLoadOptions::default()
                    .with_bulk_op_id(bulk_op_id)
                    .with_expected_table_version(version),
            )
            .await
            .expect("bulk load succeeds");

        assert_eq!(receipt, expected_receipt);

        let received = server.received_requests().await.expect("requests recorded");
        assert_eq!(received.len(), 1);
        let (decoded_schema, decoded_batches) = decode_ipc_batches(&received[0].body);
        assert_eq!(decoded_schema, schema);
        assert_eq!(decoded_batches, vec![batch_a, batch_b]);
    }
}
