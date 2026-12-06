//! Sends one caller-sealed Arrow batch under a stable durable identity.
//!
//! The row producer exists because JSON rows have to be accumulated, projected
//! and sealed before anything durable can happen. A caller that already holds
//! an Arrow [`RecordBatch`] has none of that work left: the batch *is* the
//! unit, so buffering it would only delay it and coalescing it with a neighbour
//! would destroy the one-batch-one-identity relationship the server's duplicate
//! suppression depends on. This owner therefore seals and sends exactly one
//! batch per call, reusing the same [`BatchSink`], byte budget and stable error
//! contract the producer path uses.

use std::sync::Arc;

use arrow::ipc::CompressionType;
use arrow::ipc::writer::{IpcWriteOptions, StreamWriter};
use arrow::record_batch::RecordBatch;
use uuid::Uuid;
use wyrd_spec::vala::ids::TableVersion;

use crate::config::QueueConfig;
use crate::error::WyrdQueueError;
use crate::producer::{ClientByteBudget, ClientByteGuard};
use crate::sink::{BatchSink, DurableBatchAck, OwnedIpcBytes, SealedBatch, SinkError};

/// Attempts one identical sealed batch is sent before its ambiguity is fatal.
///
/// A retryable settlement means the server may or may not have committed the
/// batch. Resending the *same* `batch_id` is therefore safe — Scribe suppresses
/// the duplicate source — and is the only resolution that keeps the caller's
/// one logical batch one durable batch.
const SEND_ATTEMPTS: u32 = 3;

/// Initial backoff before the first identical resend.
const RETRY_BACKOFF_INITIAL_MS: u64 = 10;

/// Ceiling for the doubling resend backoff.
const RETRY_BACKOFF_MAX_MS: u64 = 1_000;

/// Seals and sends one caller-built Arrow batch per call.
///
/// Constructed from the same sink, budget and tuning the row producers of a
/// client handle share, so a caller-sealed batch is charged against the same
/// handle-wide byte ceiling and settles through the same transport as every
/// buffered row.
pub struct SealedBatchSender {
    /// The shared transport every batch from this client settles through.
    sink: Arc<dyn BatchSink<ClientByteGuard>>,
    /// The handle-wide byte ceiling this batch's frame is charged against.
    budget: ClientByteBudget,
    /// The frame ceiling and other accepted queue limits.
    config: QueueConfig,
}

impl SealedBatchSender {
    /// Builds a sender over one client handle's shared sink and byte budget.
    #[must_use]
    pub fn new(
        sink: Arc<dyn BatchSink<ClientByteGuard>>,
        budget: ClientByteBudget,
        config: QueueConfig,
    ) -> Self {
        Self {
            sink,
            budget,
            config,
        }
    }

    /// Seals `batch` for `table` at `table_version` and settles it under one
    /// stable identity.
    ///
    /// The batch is encoded exactly once, charged against the handle budget
    /// once, and given one UUIDv7 that survives every resend, so an ambiguous
    /// settlement resolves to the same durable batch rather than a second one.
    /// The schema is the caller's: this owner never adds, drops or reorders a
    /// column, because the destination table's contract is the server's to
    /// enforce and a client that pre-judged it would be a second implementation
    /// of it.
    ///
    /// # Errors
    ///
    /// Returns [`WyrdQueueError::PayloadTooLarge`] when the encoded frame
    /// exceeds the accepted message ceiling, [`WyrdQueueError::Backpressure`]
    /// when the handle's byte or live-batch envelope cannot cover it,
    /// [`WyrdQueueError::SchemaParse`] when the batch cannot be encoded, and
    /// [`WyrdQueueError::Sink`] carrying the server's stable refusal — or the
    /// last ambiguity after [`SEND_ATTEMPTS`] identical resends.
    pub async fn send(
        &self,
        table: &str,
        table_version: TableVersion,
        batch: &RecordBatch,
    ) -> Result<DurableBatchAck, WyrdQueueError> {
        let frame = encode_ipc_lz4(batch, self.config.max_message_bytes)?;
        let guard = self.budget.reserve_sealed(frame.len())?;
        let rows = batch.num_rows() as u64;
        let sealed = SealedBatch {
            table: table.to_owned(),
            table_version,
            batch_id: Uuid::now_v7().into_bytes(),
            frame: OwnedIpcBytes::new(frame, guard),
            rows,
            request_id: None,
            producer_traces: Vec::new(),
        };
        self.settle(&sealed).await
    }

    /// Settles one already-sealed batch, resending the same identity on doubt.
    ///
    /// # Errors
    ///
    /// Returns the terminal refusal immediately, or the final ambiguity once
    /// the identical resends are exhausted.
    async fn settle(
        &self,
        sealed: &SealedBatch<ClientByteGuard>,
    ) -> Result<DurableBatchAck, WyrdQueueError> {
        let mut backoff = RETRY_BACKOFF_INITIAL_MS;
        for attempt in 1..=SEND_ATTEMPTS {
            match self.sink.send(sealed).await {
                Ok(ack) => return Ok(ack),
                Err(SinkError::Terminal(error)) => return Err(WyrdQueueError::Sink(error)),
                Err(SinkError::Retryable(error)) => {
                    if attempt == SEND_ATTEMPTS {
                        return Err(WyrdQueueError::Sink(error));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(backoff)).await;
                    backoff = (backoff * 2).min(RETRY_BACKOFF_MAX_MS);
                }
            }
        }
        unreachable!("the loop returns on its final attempt")
    }
}

/// Encodes one Arrow batch as a single-batch LZ4-compressed IPC stream of at
/// most `limit` bytes.
///
/// Used by [`SealedBatchSender::send`] to shrink wide caller-sealed Arrow
/// batches on the wire before gRPC framing while enforcing `limit`.
///
/// # Errors
///
/// Returns [`WyrdQueueError::PayloadTooLarge`] as soon as the stream would
/// exceed `limit`, and [`WyrdQueueError::SchemaParse`] when the writer cannot
/// be built, cannot write the batch, or cannot close the stream.
fn encode_ipc_lz4(batch: &RecordBatch, limit: usize) -> Result<Vec<u8>, WyrdQueueError> {
    let options = IpcWriteOptions::default()
        .try_with_compression(Some(CompressionType::LZ4_FRAME))
        .map_err(|e| WyrdQueueError::SchemaParse(format!("IPC compression init failed: {e}")))?;
    encode_ipc_with_options(batch, limit, Some(options))
}

/// Encodes one Arrow batch as a single-batch uncompressed IPC stream of at
/// most `limit` bytes.
///
/// The output buffer grows exactly and never past `limit`, so a caller that
/// reserved `limit` bytes before encoding has covered every byte the encoder
/// can allocate.
///
/// # Errors
///
/// Returns [`WyrdQueueError::PayloadTooLarge`] as soon as the stream would
/// exceed `limit`, and [`WyrdQueueError::SchemaParse`] when the writer cannot
/// be built, cannot write the batch, or cannot close the stream.
pub(crate) fn encode_ipc(batch: &RecordBatch, limit: usize) -> Result<Vec<u8>, WyrdQueueError> {
    encode_ipc_with_options(batch, limit, None)
}

/// Encodes one Arrow batch with optional IPC write options into a capped buffer.
///
/// # Errors
///
/// Returns [`WyrdQueueError::PayloadTooLarge`] as soon as the stream would
/// exceed `limit`, and [`WyrdQueueError::SchemaParse`] when the writer cannot
/// be built, cannot write the batch, or cannot close the stream.
fn encode_ipc_with_options(
    batch: &RecordBatch,
    limit: usize,
    options: Option<IpcWriteOptions>,
) -> Result<Vec<u8>, WyrdQueueError> {
    let mut buffer = CappedBuffer {
        bytes: Vec::new(),
        limit,
        exceeded: false,
    };
    let encoded = (|| {
        let mut writer = match options {
            Some(options) => {
                StreamWriter::try_new_with_options(&mut buffer, batch.schema_ref(), options)
            }
            None => StreamWriter::try_new(&mut buffer, batch.schema_ref()),
        }
        .map_err(|e| format!("IPC writer init failed: {e}"))?;
        writer
            .write(batch)
            .map_err(|e| format!("IPC write failed: {e}"))?;
        writer
            .finish()
            .map_err(|e| format!("IPC finish failed: {e}"))
    })();
    match encoded {
        Ok(()) => Ok(buffer.bytes),
        Err(_) if buffer.exceeded => Err(WyrdQueueError::PayloadTooLarge),
        Err(message) => Err(WyrdQueueError::SchemaParse(message)),
    }
}

/// IPC output buffer that refuses to grow past a byte ceiling.
struct CappedBuffer {
    /// Encoded bytes so far.
    bytes: Vec<u8>,
    /// Largest stream, and capacity, the buffer may hold.
    limit: usize,
    /// Whether a write was refused for exceeding `limit`.
    exceeded: bool,
}

impl std::io::Write for CappedBuffer {
    /// Appends `data`, growing capacity at most to `limit`.
    ///
    /// # Errors
    ///
    /// Returns an IO error, recording the refusal, when `data` would take the
    /// stream past `limit`.
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let needed = self.bytes.len().saturating_add(data.len());
        if needed > self.limit {
            self.exceeded = true;
            return Err(std::io::Error::other(
                "IPC stream exceeds the message ceiling",
            ));
        }
        if needed > self.bytes.capacity() {
            let target = needed
                .max(self.bytes.capacity().saturating_mul(2))
                .min(self.limit);
            self.bytes.reserve_exact(target - self.bytes.len());
        }
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    /// Nothing is buffered outside `bytes`.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::Arc;

    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::ipc::reader::StreamReader;
    use arrow::record_batch::RecordBatch;

    use super::encode_ipc_lz4;
    use crate::error::WyrdQueueError;

    /// Proves `encode_ipc_lz4` writes a valid LZ4-compressed IPC stream that
    /// `StreamReader` decodes identically and enforces the byte ceiling.
    ///
    /// # Panics
    ///
    /// Panics if fixture construction, LZ4 IPC encoding/decoding, or ceiling
    /// assertions fail.
    #[test]
    fn encode_ipc_lz4_roundtrips_and_enforces_limit() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from_iter_values(0..512_i64)),
                Arc::new(StringArray::from(vec!["repeated-payload-segment"; 512])),
            ],
        )
        .expect("fixture batch");

        let encoded = encode_ipc_lz4(&batch, 1024 * 1024).expect("encodes with LZ4");
        assert!(
            encoded.len() < batch.get_array_memory_size(),
            "LZ4 frame should shrink repetitive batch"
        );
        let mut reader = StreamReader::try_new(Cursor::new(encoded.as_slice()), None)
            .expect("StreamReader decodes LZ4 IPC");
        let decoded = reader.next().expect("one batch").expect("valid batch");
        assert_eq!(decoded, batch);
        assert!(reader.next().is_none());

        let too_small = encode_ipc_lz4(&batch, 32).expect_err("ceiling is enforced");
        assert!(matches!(too_small, WyrdQueueError::PayloadTooLarge));
    }
}
