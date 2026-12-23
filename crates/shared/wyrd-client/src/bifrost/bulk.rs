//! Atomic synchronous bulk load over streaming Arrow IPC.
//!
//! [`BulkLoadOptions`] configures one `POST /v1/bifrost/tables/{namespace}/{name}/bulk-load`
//! request, and [`execute_bulk_load`] streams [`RecordBatch`]es incrementally as
//! an Arrow IPC stream without buffering the full dataset in memory.

use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, PoisonError};

use arrow::datatypes::{DataType, Schema, SchemaRef};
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

/// Computes the concurrency for pipelined Arrow IPC batch encoding from an
/// available CPU count without an arbitrary upper cap.
///
/// Uses half of `available_cpus` (minimum `2` on multi-core hosts, `1` on
/// single-core hosts so encoding stays sequential) to keep LZ4 compression
/// ahead of network I/O while scaling proportionally with host parallelism.
const fn ipc_encode_concurrency_for_cpus(available_cpus: usize) -> usize {
    if available_cpus <= 1 {
        1
    } else {
        let half = available_cpus / 2;
        if half < 2 { 2 } else { half }
    }
}

/// Computes the concurrency for pipelined Arrow IPC batch encoding from
/// [`std::thread::available_parallelism`].
fn ipc_encode_concurrency() -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    ipc_encode_concurrency_for_cpus(cpus)
}

/// Returns `true` when `schema` contains any [`DataType::Dictionary`] column,
/// directly or nested inside a composite type.
///
/// Dictionary columns carry stream-level dictionary ID state across batches in
/// Arrow IPC, so schemas containing them must fall back to sequential
/// [`StreamWriter`] encoding rather than stateless per-batch workers.
fn schema_contains_dictionary(schema: &Schema) -> bool {
    schema
        .fields()
        .iter()
        .any(|field| data_type_contains_dictionary(field.data_type()))
}

/// Recursively inspects `data_type` for any [`DataType::Dictionary`] leaf or
/// nested child field.
fn data_type_contains_dictionary(data_type: &DataType) -> bool {
    match data_type {
        DataType::Dictionary(_, _) => true,
        DataType::List(field)
        | DataType::LargeList(field)
        | DataType::FixedSizeList(field, _)
        | DataType::ListView(field)
        | DataType::LargeListView(field)
        | DataType::Map(field, _) => data_type_contains_dictionary(field.data_type()),
        DataType::Struct(fields) => fields
            .iter()
            .any(|field| data_type_contains_dictionary(field.data_type())),
        DataType::Union(fields, _) => fields
            .iter()
            .any(|(_, field)| data_type_contains_dictionary(field.data_type())),
        DataType::RunEndEncoded(run_ends, values) => {
            data_type_contains_dictionary(run_ends.data_type())
                || data_type_contains_dictionary(values.data_type())
        }
        _ => false,
    }
}

/// Bounded pool of reusable [`StreamWriter`] instances for stateless per-batch
/// Arrow IPC encoding on blocking worker threads.
///
/// Each pooled writer retains its internal FlatBuffer builder and compression
/// scratch buffers across batches while stripping its initial schema header so
/// only the stream's leading writer emits the schema message and EOS trailer.
/// Callers must only use this pool for schemas without [`DataType::Dictionary`]
/// fields.
struct BatchEncoderPool {
    /// Arrow schema shared by every lazily initialized pooled [`StreamWriter`].
    schema: SchemaRef,
    /// Arrow IPC write options (including compression codec) applied to each
    /// pooled [`StreamWriter`].
    ipc_options: IpcWriteOptions,
    /// Idle [`StreamWriter`] instances retained across batches so their
    /// internal FlatBuffer and compression scratch buffers are reused.
    writers: Mutex<Vec<StreamWriter<Vec<u8>>>>,
}

impl BatchEncoderPool {
    /// Creates an empty pool pre-sized for `capacity` concurrent encoders.
    fn new(schema: SchemaRef, ipc_options: IpcWriteOptions, capacity: usize) -> Self {
        Self {
            schema,
            ipc_options,
            writers: Mutex::new(Vec::with_capacity(capacity)),
        }
    }

    /// Encodes a single `batch` into its Arrow IPC message frame bytes using a
    /// pooled [`StreamWriter`].
    ///
    /// # Errors
    ///
    /// Returns [`std::io::Error`] if initializing a worker writer or encoding
    /// `batch` fails.
    fn encode_batch(&self, batch: &RecordBatch) -> Result<Bytes, std::io::Error> {
        let maybe_writer = {
            let mut guard = self.writers.lock().unwrap_or_else(PoisonError::into_inner);
            guard.pop()
        };

        let mut writer = if let Some(writer) = maybe_writer {
            writer
        } else {
            let mut writer = StreamWriter::try_new_with_options(
                Vec::new(),
                self.schema.as_ref(),
                self.ipc_options.clone(),
            )
            .map_err(|err| {
                std::io::Error::other(format!(
                    "failed to initialize Arrow IPC batch encoder: {err}"
                ))
            })?;
            // The stream's leading writer emits the single schema header;
            // worker writers only emit per-batch IPC messages.
            writer.get_mut().clear();
            writer
        };

        writer.write(batch).map_err(|err| {
            std::io::Error::other(format!("failed to encode Arrow IPC batch: {err}"))
        })?;
        let chunk = std::mem::take(writer.get_mut());

        {
            let mut guard = self.writers.lock().unwrap_or_else(PoisonError::into_inner);
            guard.push(writer);
        }

        Ok(Bytes::from(chunk))
    }
}

/// Encodes a stream of Arrow [`RecordBatch`]es into an incremental stream of
/// Arrow IPC byte chunks.
///
/// The IPC schema header is written during setup so schema or compression
/// errors surface before any HTTP request is dispatched. For schemas without
/// [`DataType::Dictionary`] fields, per-batch IPC encoding (including LZ4
/// compression) is pipelined across a bounded, order-preserving blocking worker
/// pool sized from [`std::thread::available_parallelism`], followed by the
/// single EOS trailer on completion. Dictionary-typed schemas fall back to
/// sequential [`StreamWriter`] encoding to preserve stream-level dictionary
/// tracking.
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
    let mut header_writer =
        StreamWriter::try_new_with_options(Vec::new(), schema.as_ref(), ipc_options.clone())
            .map_err(|err| WyrdError::Validation {
                message: format!("failed to initialize Arrow IPC stream writer: {err}"),
                details: serde_json::json!({}),
            })?;

    let concurrency = ipc_encode_concurrency();
    let use_parallel = !schema_contains_dictionary(schema.as_ref()) && concurrency > 1;
    let schema_cloned = Arc::clone(schema);

    Ok(async_stream::try_stream! {
        let header = std::mem::take(header_writer.get_mut());
        if !header.is_empty() {
            yield Bytes::from(header);
        }

        if use_parallel {
            let pool = Arc::new(BatchEncoderPool::new(schema_cloned, ipc_options, concurrency));
            let mut encoded_batches = std::pin::pin!(
                batches
                    .map(move |batch_result| {
                        let pool = Arc::clone(&pool);
                        async move {
                            let batch = batch_result.map_err(|err| {
                                std::io::Error::other(format!("bulk load batch stream error: {err}"))
                            })?;
                            tokio::task::spawn_blocking(move || pool.encode_batch(&batch))
                                .await
                                .map_err(|err| {
                                    std::io::Error::other(format!(
                                        "Arrow IPC encode worker panicked or cancelled: {err}"
                                    ))
                                })?
                        }
                    })
                    .buffered(concurrency)
            );

            while let Some(chunk_result) = encoded_batches.next().await {
                let chunk = chunk_result?;
                if !chunk.is_empty() {
                    yield chunk;
                }
            }
        } else {
            let mut batches = std::pin::pin!(batches);
            while let Some(batch_result) = batches.next().await {
                let batch = batch_result.map_err(|err| {
                    std::io::Error::other(format!("bulk load batch stream error: {err}"))
                })?;
                header_writer.write(&batch).map_err(|err| {
                    std::io::Error::other(format!("failed to encode Arrow IPC batch: {err}"))
                })?;
                let chunk = std::mem::take(header_writer.get_mut());
                if !chunk.is_empty() {
                    yield Bytes::from(chunk);
                }
            }
        }

        header_writer.finish().map_err(|err| {
            std::io::Error::other(format!("failed to finish Arrow IPC stream: {err}"))
        })?;
        let trailer = std::mem::take(header_writer.get_mut());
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

    use arrow::array::{DictionaryArray, Int32Array, Int64Array, StringArray};
    use arrow::buffer::Buffer;
    use arrow::datatypes::{DataType, Field, Int32Type, Schema, SchemaRef};
    use arrow::ipc::CompressionType;
    use arrow::ipc::reader::{StreamDecoder, StreamReader};
    use arrow::ipc::writer::{IpcWriteOptions, StreamWriter};
    use arrow::record_batch::RecordBatch;
    use futures_util::{StreamExt, stream};
    use uuid::Uuid;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use wyrd_queue::{MockSink, QueueConfig};
    use wyrd_spec::vala::api::{BifrostTableName, BulkLoadReceipt};
    use wyrd_spec::vala::ids::TableVersion;

    use super::{
        BulkLoadOptions, encode_ipc_stream, ipc_encode_concurrency_for_cpus,
        schema_contains_dictionary,
    };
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
            tenant: Some("acme".to_owned()),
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
            .and(path(
                "/v1/tenants/acme/bifrost/tables/ns.sub/events/bulk-load",
            ))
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

    /// Decodes a sequence of Arrow IPC byte chunks incrementally through
    /// [`StreamDecoder`] and verifies the stream terminates cleanly at EOS.
    ///
    /// # Panics
    ///
    /// Panics if any chunk fails to decode or if the stream lacks a valid EOS
    /// marker.
    fn decode_ipc_chunks_via_stream_decoder(chunks: &[bytes::Bytes]) -> Vec<RecordBatch> {
        let mut decoder = StreamDecoder::new();
        let mut batches = Vec::new();
        for chunk in chunks {
            let mut buffer = Buffer::from(chunk.as_ref());
            while !buffer.is_empty() {
                if let Some(batch) = decoder.decode(&mut buffer).expect("valid IPC chunk") {
                    batches.push(batch);
                }
            }
        }
        decoder.finish().expect("valid IPC EOS marker");
        batches
    }

    /// Multi-batch parallel LZ4 IPC encoding preserves exact batch order,
    /// decodes identically through [`StreamDecoder`], and emits wire bytes
    /// byte-for-byte identical to a single sequential [`StreamWriter`].
    ///
    /// # Panics
    ///
    /// Panics if decoding, ordering, or byte-for-byte framing assertions fail.
    #[tokio::test]
    async fn encode_ipc_stream_parallel_lz4_decodes_via_stream_decoder_and_matches_sequential() {
        let schema = sample_schema();
        let expected_batches: Vec<RecordBatch> = (0..24)
            .map(|idx| sample_batch(&schema, idx * 64, 64))
            .collect();
        let input = stream::iter(
            expected_batches
                .clone()
                .into_iter()
                .map(Ok::<RecordBatch, std::io::Error>),
        );

        let ipc_stream =
            encode_ipc_stream(&schema, input, Some(CompressionType::LZ4_FRAME)).expect("stream");
        let chunks: Vec<bytes::Bytes> = ipc_stream
            .map(|item| item.expect("chunk encodes"))
            .collect()
            .await;

        assert_eq!(
            chunks.len(),
            expected_batches.len() + 2,
            "expected 1 schema header + {} batch frames + 1 EOS trailer",
            expected_batches.len()
        );

        let decoded = decode_ipc_chunks_via_stream_decoder(&chunks);
        assert_eq!(decoded, expected_batches);

        let options = IpcWriteOptions::default()
            .try_with_compression(Some(CompressionType::LZ4_FRAME))
            .expect("lz4 options");
        let mut sequential =
            StreamWriter::try_new_with_options(Vec::new(), schema.as_ref(), options)
                .expect("sequential writer");
        for batch in &expected_batches {
            sequential.write(batch).expect("sequential batch write");
        }
        let sequential_bytes = sequential.into_inner().expect("sequential finish");
        let parallel_bytes: Vec<u8> = chunks.iter().flat_map(|c| c.iter().copied()).collect();
        assert_eq!(parallel_bytes, sequential_bytes);
    }

    /// Schemas containing [`DataType::Dictionary`] fields (top-level or nested)
    /// are detected by [`schema_contains_dictionary`] and fall back to
    /// sequential [`StreamWriter`] encoding, round-tripping cleanly through
    /// [`StreamDecoder`].
    ///
    /// # Panics
    ///
    /// Panics if dictionary detection or IPC round-trip assertions fail.
    #[tokio::test]
    async fn encode_ipc_stream_dictionary_schema_falls_back_sequentially_and_round_trips() {
        assert!(!schema_contains_dictionary(sample_schema().as_ref()));

        let nested_dict_schema = Schema::new(vec![Field::new(
            "tags",
            DataType::List(Arc::new(Field::new(
                "item",
                DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
                true,
            ))),
            false,
        )]);
        assert!(schema_contains_dictionary(&nested_dict_schema));

        let dict_schema = Arc::new(Schema::new(vec![Field::new(
            "category",
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
            false,
        )]));
        assert!(schema_contains_dictionary(dict_schema.as_ref()));

        let dict_a = DictionaryArray::<Int32Type>::try_new(
            Int32Array::from(vec![0, 1, 0]),
            Arc::new(StringArray::from(vec!["alpha", "beta"])),
        )
        .expect("dict array a");
        let dict_b = DictionaryArray::<Int32Type>::try_new(
            Int32Array::from(vec![1, 0]),
            Arc::new(StringArray::from(vec!["alpha", "beta"])),
        )
        .expect("dict array b");
        let batch_a = RecordBatch::try_new(Arc::clone(&dict_schema), vec![Arc::new(dict_a)])
            .expect("dict batch a");
        let batch_b = RecordBatch::try_new(Arc::clone(&dict_schema), vec![Arc::new(dict_b)])
            .expect("dict batch b");

        let input = stream::iter(vec![
            Ok::<RecordBatch, std::io::Error>(batch_a.clone()),
            Ok(batch_b.clone()),
        ]);
        let ipc_stream = encode_ipc_stream(&dict_schema, input, Some(CompressionType::LZ4_FRAME))
            .expect("stream");
        let chunks: Vec<bytes::Bytes> = ipc_stream
            .map(|item| item.expect("chunk encodes"))
            .collect()
            .await;

        let decoded = decode_ipc_chunks_via_stream_decoder(&chunks);
        assert_eq!(decoded, vec![batch_a, batch_b]);
    }

    /// Parallel IPC encoding concurrency scales proportionally with available
    /// CPU count without an arbitrary upper cap, while keeping single-core
    /// hosts sequential.
    #[test]
    fn ipc_encode_concurrency_scales_proportionally_without_fixed_cap() {
        assert_eq!(ipc_encode_concurrency_for_cpus(0), 1);
        assert_eq!(ipc_encode_concurrency_for_cpus(1), 1);
        assert_eq!(ipc_encode_concurrency_for_cpus(2), 2);
        assert_eq!(ipc_encode_concurrency_for_cpus(4), 2);
        assert_eq!(ipc_encode_concurrency_for_cpus(16), 8);
        assert_eq!(ipc_encode_concurrency_for_cpus(32), 16);
        assert_eq!(ipc_encode_concurrency_for_cpus(64), 32);
    }
}
