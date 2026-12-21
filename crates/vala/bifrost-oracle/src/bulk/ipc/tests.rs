use std::time::Duration;

use arrow::array::{Int64Array, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::ipc::CompressionType;
use arrow::ipc::writer::{IpcWriteOptions, StreamWriter};
use futures_util::stream;

use super::*;
use crate::resources::bounded_memory_pool;

/// Builds a sample Arrow `RecordBatch` with `rows` rows.
fn sample_batch(rows: usize) -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("label", DataType::Utf8, false),
    ]));
    let ids: Vec<i64> = (0..rows)
        .map(|idx| i64::try_from(idx).expect("row index fits i64"))
        .collect();
    let labels: Vec<String> = (0..rows).map(|idx| format!("row-{idx:06}")).collect();
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(ids)),
            Arc::new(StringArray::from(labels)),
        ],
    )
    .expect("sample batch builds")
}

/// Encodes `batches` into an Arrow IPC stream with optional compression.
fn encode_ipc_stream(batches: &[RecordBatch], compression: Option<CompressionType>) -> Vec<u8> {
    let mut buf = Vec::new();
    let options = match compression {
        Some(codec) => IpcWriteOptions::default()
            .try_with_compression(Some(codec))
            .expect("valid IPC compression codec"),
        None => IpcWriteOptions::default(),
    };
    let mut writer = StreamWriter::try_new_with_options(&mut buf, &batches[0].schema(), options)
        .expect("IPC StreamWriter opens");
    for batch in batches {
        writer.write(batch).expect("IPC batch writes");
    }
    writer.finish().expect("IPC stream finishes");
    buf
}

/// Splits `bytes` into fixed-size chunks for testing arbitrary TCP framing.
fn chunked_stream(
    bytes: Vec<u8>,
    chunk_size: usize,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Unpin {
    let chunks: Vec<Result<Bytes, std::io::Error>> = bytes
        .chunks(chunk_size.max(1))
        .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
        .collect();
    stream::iter(chunks)
}

/// Uncompressed and LZ4-compressed Arrow IPC streams decode cleanly across
/// arbitrary small chunk boundaries and release all memory-pool bytes on drop.
#[tokio::test]
async fn decodes_uncompressed_and_lz4_across_chunk_boundaries() {
    for compression in [None, Some(CompressionType::LZ4_FRAME)] {
        let b1 = sample_batch(64);
        let b2 = sample_batch(32);
        let wire = encode_ipc_stream(&[b1.clone(), b2.clone()], compression);
        let pool = bounded_memory_pool(16 * 1024 * 1024);
        let (tx, mut rx) = mpsc::channel(4);
        let config = BulkIngestConfig::default();
        let cancel = CancellationToken::new();

        let reader_pool = Arc::clone(&pool);
        let reader_task = tokio::spawn(async move {
            stream_ipc_to_channel(
                chunked_stream(wire, 17),
                tx,
                reader_pool,
                &config,
                16,
                cancel,
            )
            .await
        });

        let mut decoded = Vec::new();
        while let Some(reserved) = rx.recv().await {
            decoded.push(reserved.batch);
        }
        let count = reader_task
            .await
            .expect("reader task joins")
            .expect("stream decodes");
        assert_eq!(count, 2);
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].num_rows(), 64);
        assert_eq!(decoded[1].num_rows(), 32);
        // Backing buffers stay charged while `decoded` holds the batches.
        assert!(pool.reserved() > 0);
        drop(decoded);
        assert_eq!(pool.reserved(), 0);
    }
}

/// An idle stream that stalls beyond `idle_read_timeout` fails with
/// `BulkIngestError::Timeout` and leaves zero bytes reserved in the pool.
#[tokio::test]
async fn idle_read_timeout_returns_timeout_and_releases_pool() {
    let pool = bounded_memory_pool(4 * 1024 * 1024);
    let (tx, _rx) = mpsc::channel(2);
    let config = BulkIngestConfig {
        idle_read_timeout: Duration::from_millis(25),
        ..BulkIngestConfig::default()
    };
    let cancel = CancellationToken::new();
    let stalled = stream::pending::<Result<Bytes, std::io::Error>>();

    let error = stream_ipc_to_channel(stalled, tx, Arc::clone(&pool), &config, 16, cancel)
        .await
        .expect_err("stalled stream must time out");
    assert!(matches!(error, BulkIngestError::Timeout { .. }));
    assert_eq!(pool.reserved(), 0);
}

/// A decoded batch larger than `max_decoded_frame_bytes` is rejected with
/// `PayloadTooLarge` and leaves zero bytes reserved in the pool.
#[tokio::test]
async fn oversized_decoded_frame_rejected_and_releases_pool() {
    let batch = sample_batch(512);
    let wire = encode_ipc_stream(&[batch], None);
    let pool = bounded_memory_pool(16 * 1024 * 1024);
    let (tx, _rx) = mpsc::channel(2);
    let config = BulkIngestConfig {
        max_decoded_frame_bytes: 512,
        ..BulkIngestConfig::default()
    };
    let cancel = CancellationToken::new();

    let error = stream_ipc_to_channel(
        chunked_stream(wire, 128),
        tx,
        Arc::clone(&pool),
        &config,
        16,
        cancel,
    )
    .await
    .expect_err("oversized decoded batch must be rejected");
    assert!(matches!(error, BulkIngestError::PayloadTooLarge { .. }));
    assert_eq!(pool.reserved(), 0);
}

/// A malformed or truncated IPC stream is rejected with `InvalidStream`
/// and leaves zero bytes reserved in the pool.
#[tokio::test]
async fn malformed_and_truncated_streams_rejected_and_release_pool() {
    let pool = bounded_memory_pool(4 * 1024 * 1024);
    let config = BulkIngestConfig::default();

    let (tx, _rx) = mpsc::channel(2);
    let garbage = chunked_stream(b"not-an-arrow-ipc-stream".to_vec(), 8);
    let error = stream_ipc_to_channel(
        garbage,
        tx,
        Arc::clone(&pool),
        &config,
        16,
        CancellationToken::new(),
    )
    .await
    .expect_err("garbage must be rejected");
    assert!(matches!(error, BulkIngestError::InvalidStream { .. }));
    assert_eq!(pool.reserved(), 0);

    let batch = sample_batch(32);
    let mut truncated = encode_ipc_stream(&[batch], None);
    truncated.truncate(truncated.len() / 2);
    let (tx, _rx) = mpsc::channel(2);
    let error = stream_ipc_to_channel(
        chunked_stream(truncated, 32),
        tx,
        Arc::clone(&pool),
        &config,
        16,
        CancellationToken::new(),
    )
    .await
    .expect_err("truncated stream must be rejected");
    assert!(matches!(error, BulkIngestError::InvalidStream { .. }));
    assert_eq!(pool.reserved(), 0);
}

/// When the shared `MemoryPool` cannot reserve memory for the decoded batch,
/// the reader fails with `CapacityExceeded` and leaves `pool.reserved() == 0`.
#[tokio::test]
async fn memory_pool_oom_returns_capacity_exceeded_with_zero_leak() {
    let batch = sample_batch(256);
    let wire = encode_ipc_stream(&[batch], None);
    let tiny_pool = bounded_memory_pool(256);
    let (tx, _rx) = mpsc::channel(2);
    let config = BulkIngestConfig::default();

    let error = stream_ipc_to_channel(
        chunked_stream(wire, 64),
        tx,
        Arc::clone(&tiny_pool),
        &config,
        16,
        CancellationToken::new(),
    )
    .await
    .expect_err("tiny pool must fail with capacity exceeded");
    assert!(matches!(error, BulkIngestError::CapacityExceeded { .. }));
    assert_eq!(tiny_pool.reserved(), 0);
}

/// A frame whose wire length exceeds `max_wire_message_bytes` by even a
/// single byte is rejected with `PayloadTooLarge` when completing across
/// small chunks, leaving `pool.reserved() == 0`.
#[tokio::test]
async fn frame_completing_above_max_wire_message_bytes_rejected() {
    let batch = sample_batch(64);
    let wire = encode_ipc_stream(&[batch], None);
    // Find the first RecordBatch message's exact wire length (skip schema).
    let schema_meta_len = usize::try_from(u32::from_le_bytes([wire[4], wire[5], wire[6], wire[7]]))
        .expect("schema meta len fits usize");
    let batch_offset = 8 + schema_meta_len;
    let batch_meta_len = usize::try_from(u32::from_le_bytes([
        wire[batch_offset + 4],
        wire[batch_offset + 5],
        wire[batch_offset + 6],
        wire[batch_offset + 7],
    ]))
    .expect("batch meta len fits usize");
    let batch_msg =
        arrow::ipc::root_as_message(&wire[batch_offset + 8..batch_offset + 8 + batch_meta_len])
            .expect("valid batch message");
    let batch_wire_len =
        8 + batch_meta_len + usize::try_from(batch_msg.bodyLength()).expect("body len fits usize");
    assert!(batch_wire_len > schema_meta_len + 8);

    let pool = bounded_memory_pool(16 * 1024 * 1024);
    let (tx, _rx) = mpsc::channel(2);
    let config = BulkIngestConfig {
        max_wire_message_bytes: batch_wire_len - 1,
        ..BulkIngestConfig::default()
    };

    let error = stream_ipc_to_channel(
        chunked_stream(wire, 37),
        tx,
        Arc::clone(&pool),
        &config,
        16,
        CancellationToken::new(),
    )
    .await
    .expect_err("frame completing above max_wire_message_bytes must be rejected");
    assert!(matches!(
        error,
        BulkIngestError::PayloadTooLarge { bytes, limit }
            if bytes == batch_wire_len && limit == batch_wire_len - 1
    ));
    assert_eq!(pool.reserved(), 0);
}

/// A compressed LZ4 IPC batch whose wire size is small but whose declared
/// decoded buffer sum exceeds `max_decoded_frame_bytes` is rejected with
/// `PayloadTooLarge` before Arrow allocates or decompresses the batch.
#[tokio::test]
async fn pre_decode_rejects_oversized_declared_decoded_frame_before_decompression() {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "payload",
        DataType::Utf8,
        false,
    )]));
    let repeated = vec!["a".repeat(64); 2048];
    let batch = RecordBatch::try_new(schema, vec![Arc::new(StringArray::from(repeated))])
        .expect("compressible batch builds");
    let decoded_size = batch.get_array_memory_size();
    assert!(decoded_size > 128 * 1024);

    let wire = encode_ipc_stream(&[batch], Some(CompressionType::LZ4_FRAME));
    assert!(
        wire.len() < 16 * 1024,
        "LZ4 wire payload should be much smaller than decoded size: {}",
        wire.len()
    );

    // Pool is large enough for the tiny wire payload, but far too small to
    // hold the decompressed batch; pre-decode inspection must reject with
    // PayloadTooLarge before trying to reserve or decompress.
    let pool = bounded_memory_pool(32 * 1024);
    let (tx, _rx) = mpsc::channel(2);
    let config = BulkIngestConfig {
        max_decoded_frame_bytes: 32 * 1024,
        ..BulkIngestConfig::default()
    };

    let error = stream_ipc_to_channel(
        chunked_stream(wire, 128),
        tx,
        Arc::clone(&pool),
        &config,
        16,
        CancellationToken::new(),
    )
    .await
    .expect_err("oversized compressed batch must be rejected pre-decode");
    assert!(matches!(
        error,
        BulkIngestError::PayloadTooLarge { bytes, limit }
            if bytes > limit && limit == 32 * 1024
    ));
    assert_eq!(pool.reserved(), 0);
}

/// A fragmented multi-chunk IPC stream retains `wire_reservation` while a
/// partial message is buffered across chunks and releases all memory to
/// `pool.reserved() == 0` once decoded batches are dropped.
#[tokio::test]
async fn fragmented_stream_retains_wire_reservation_across_chunks_and_releases_on_finish() {
    let batch = sample_batch(128);
    let wire = encode_ipc_stream(&[batch], None);
    let split_at = wire.len() / 2;

    let (chunk_tx, chunk_rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let body = Box::pin(stream::unfold(chunk_rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }));
    let pool = bounded_memory_pool(16 * 1024 * 1024);
    let (batch_tx, mut batch_rx) = mpsc::channel(4);
    let config = BulkIngestConfig::default();

    let reader_pool = Arc::clone(&pool);
    let reader_task = tokio::spawn(async move {
        stream_ipc_to_channel(
            body,
            batch_tx,
            reader_pool,
            &config,
            16,
            CancellationToken::new(),
        )
        .await
    });

    // Send only the first half of the stream (complete schema + partial batch).
    chunk_tx
        .send(Ok(Bytes::copy_from_slice(&wire[..split_at])))
        .await
        .expect("send first fragment");

    // Poll briefly until the reader has buffered the partial batch in `wire_buf`.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while pool.reserved() == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        pool.reserved() > 0,
        "wire_reservation must remain held while partial frame awaits remaining chunks"
    );

    // Send the second half and close the stream.
    chunk_tx
        .send(Ok(Bytes::copy_from_slice(&wire[split_at..])))
        .await
        .expect("send second fragment");
    drop(chunk_tx);

    let received = batch_rx.recv().await.expect("decoded batch arrives");
    assert_eq!(received.batch.num_rows(), 128);
    drop(received);
    assert!(batch_rx.recv().await.is_none());

    let count = reader_task
        .await
        .expect("reader joins")
        .expect("stream finishes cleanly");
    assert_eq!(count, 1);
    assert_eq!(pool.reserved(), 0);
}

/// Builds a dictionary-encoded `RecordBatch` whose `DictionaryBatch`
/// contains `dict_entries` distinct strings of length `entry_len` bytes.
fn sample_dictionary_batch(dict_entries: usize, entry_len: usize, rows: usize) -> RecordBatch {
    use arrow::array::{DictionaryArray, Int32Array};
    use arrow::datatypes::Int32Type;

    let dict_values: Vec<String> = (0..dict_entries)
        .map(|idx| format!("{idx:08}-{}", "x".repeat(entry_len)))
        .collect();
    let values = Arc::new(StringArray::from(dict_values));
    let keys: Vec<i32> = (0..rows)
        .map(|idx| i32::try_from(idx % dict_entries).expect("dict key fits i32"))
        .collect();
    let keys_array = Int32Array::from(keys);
    let dict_array =
        DictionaryArray::<Int32Type>::try_new(keys_array, values).expect("dictionary array builds");
    let schema = Arc::new(Schema::new(vec![Field::new(
        "tag",
        DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
        false,
    )]));
    RecordBatch::try_new(schema, vec![Arc::new(dict_array)]).expect("dict batch builds")
}

/// Both uncompressed and LZ4-compressed `DictionaryBatch` frames whose
/// declared decoded size exceeds `max_decoded_frame_bytes` are rejected
/// with `PayloadTooLarge` before `StreamDecoder::decode`, leaving
/// `pool.reserved() == 0`.
#[tokio::test]
async fn pre_decode_rejects_oversized_dictionary_batch_uncompressed_and_compressed() {
    // 1024 entries * ~73 bytes = ~75 KiB decoded dictionary, tiny record batch (4 rows).
    let batch = sample_dictionary_batch(1024, 64, 4);

    for compression in [None, Some(CompressionType::LZ4_FRAME)] {
        let wire = encode_ipc_stream(std::slice::from_ref(&batch), compression);
        let pool = bounded_memory_pool(16 * 1024);
        let (tx, _rx) = mpsc::channel(2);
        let config = BulkIngestConfig {
            max_decoded_frame_bytes: 16 * 1024,
            ..BulkIngestConfig::default()
        };

        let error = stream_ipc_to_channel(
            chunked_stream(wire, 128),
            tx,
            Arc::clone(&pool),
            &config,
            16,
            CancellationToken::new(),
        )
        .await
        .expect_err("oversized DictionaryBatch must be rejected pre-decode");
        assert!(
            matches!(
                error,
                BulkIngestError::PayloadTooLarge { bytes, limit }
                    if bytes > limit && limit == 16 * 1024
            ),
            "expected PayloadTooLarge for compression={compression:?}, got {error:?}"
        );
        assert_eq!(pool.reserved(), 0);
    }
}

/// A valid `DictionaryBatch` charges `dict_reservation` for the lifetime of
/// `IpcStreamState` (even after the decoded `RecordBatch` is consumed and
/// dropped), releases to `pool.reserved() == 0` when the stream completes,
/// and returns `CapacityExceeded` with `pool.reserved() == 0` on OOM.
#[tokio::test]
async fn dictionary_batch_charges_retained_reservation_and_releases_on_finish_and_oom() {
    // 512 entries * ~73 bytes ≈ 37 KiB dictionary, 8 rows in RecordBatch.
    let batch = sample_dictionary_batch(512, 64, 8);
    let wire = encode_ipc_stream(std::slice::from_ref(&batch), None);

    // Split off the trailing 8-byte EOS marker so the stream stays open
    // after decoding both the DictionaryBatch and RecordBatch.
    let split_at = wire.len() - 8;

    let (chunk_tx, chunk_rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let body = Box::pin(stream::unfold(chunk_rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }));
    let pool = bounded_memory_pool(16 * 1024 * 1024);
    let (batch_tx, mut batch_rx) = mpsc::channel(4);
    let config = BulkIngestConfig::default();

    let reader_pool = Arc::clone(&pool);
    let reader_task = tokio::spawn(async move {
        stream_ipc_to_channel(
            body,
            batch_tx,
            reader_pool,
            &config,
            16,
            CancellationToken::new(),
        )
        .await
    });

    chunk_tx
        .send(Ok(Bytes::copy_from_slice(&wire[..split_at])))
        .await
        .expect("send schema + dict + batch");

    let received = batch_rx.recv().await.expect("decoded dict batch arrives");
    assert_eq!(received.batch.num_rows(), 8);
    // Drop the batch's own reservation; `dict_reservation` must remain held
    // while `IpcStreamState` / `StreamDecoder` is still alive.
    drop(received);
    assert!(
        pool.reserved() >= 32 * 1024,
        "dict_reservation must remain charged while stream is open, got {}",
        pool.reserved()
    );

    // Send EOS and finish the stream; `dict_reservation` must drop to 0.
    chunk_tx
        .send(Ok(Bytes::copy_from_slice(&wire[split_at..])))
        .await
        .expect("send EOS");
    drop(chunk_tx);

    let count = reader_task
        .await
        .expect("reader joins")
        .expect("stream finishes cleanly");
    assert_eq!(count, 1);
    assert_eq!(pool.reserved(), 0);

    // OOM case: LZ4-compressed wire payload is tiny (< 4 KiB), but the
    // decoded dictionary (~37 KiB) exceeds the 8 KiB memory pool ->
    // `dict_reservation.try_grow` fails with `CapacityExceeded` and leaves
    // `pool.reserved() == 0`.
    let compressed_wire = encode_ipc_stream(&[batch], Some(CompressionType::LZ4_FRAME));
    assert!(compressed_wire.len() < 8 * 1024);
    let tiny_pool = bounded_memory_pool(8 * 1024);
    let (oom_tx, _oom_rx) = mpsc::channel(2);
    let oom_config = BulkIngestConfig::default();
    let oom_err = stream_ipc_to_channel(
        chunked_stream(compressed_wire, 128),
        oom_tx,
        Arc::clone(&tiny_pool),
        &oom_config,
        16,
        CancellationToken::new(),
    )
    .await
    .expect_err("tiny pool must reject DictionaryBatch with CapacityExceeded");
    assert!(
        matches!(oom_err, BulkIngestError::CapacityExceeded { .. }),
        "expected CapacityExceeded, got {oom_err:?}"
    );
    assert_eq!(tiny_pool.reserved(), 0);
}

/// Retaining a tiny slice after siblings drop keeps the full backing
/// allocation charge alive without duplicating charges across aliases, and
/// releases back to zero when the final slice drops.
#[test]
fn tiny_slice_retains_full_backing_charge_without_alias_duplication() {
    let pool = bounded_memory_pool(16 << 20);
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let n = 1_000_usize;
    let ids: Vec<i64> = (0..i64::try_from(n).expect("n fits i64")).collect();
    let payloads: Vec<String> = (0..n)
        .map(|i| format!("row-{i:04}-{}", "z".repeat(256)))
        .collect();
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(arrow::array::Int64Array::from(ids)),
            Arc::new(arrow::array::StringArray::from(payloads)),
        ],
    )
    .expect("build batch");
    let original_bytes = batch_buffer_bytes(&batch);
    assert!(original_bytes >= 256 * 1024);

    let reserved = ReservedBatch::try_new(batch, &pool, "test-s1-slice").expect("reserve");
    let charged_initial = pool.reserved();
    assert!(
        charged_initial >= original_bytes,
        "initial charge ({charged_initial}) must cover full backing bytes ({original_bytes})"
    );

    let (tiny, rest) = reserved.split_at(1);
    assert_eq!(
        pool.reserved(),
        charged_initial,
        "splitting into aliases must not duplicate backing charges"
    );
    drop(rest);
    assert_eq!(
        pool.reserved(),
        charged_initial,
        "retaining 1-row slice must keep full backing allocation charged after sibling drops"
    );

    // Re-wrapping an already-governed slice must reuse its existing charge.
    let alias =
        ReservedBatch::try_new(tiny.batch.clone(), &pool, "test-s1-alias").expect("alias reserve");
    assert_eq!(
        pool.reserved(),
        charged_initial,
        "re-governing an aliased slice must not double-charge"
    );
    drop(tiny);
    assert_eq!(
        pool.reserved(),
        charged_initial,
        "charge must stay alive while second alias holds the backing buffer"
    );
    drop(alias);
    assert_eq!(
        pool.reserved(),
        0,
        "pool.reserved() must return to 0 after last alias drops"
    );
}

/// Converting a governed `ReservedBatch` into a Vortex `ArrayRef` retains
/// the shared backing charge after `ReservedBatch` itself is dropped, until
/// Vortex drops its buffer view.
#[test]
fn vortex_conversion_retains_governed_charge_after_reserved_batch_drops() {
    use vortex::VortexSessionDefault as _;
    use vortex::arrow::ArrowSessionExt as _;

    let pool = bounded_memory_pool(16 << 20);
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let n = 512_usize;
    let ids: Vec<i64> = (0..i64::try_from(n).expect("n fits i64")).collect();
    let payloads: Vec<String> = (0..n)
        .map(|i| format!("vtx-{i:04}-{}", "v".repeat(256)))
        .collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(arrow::array::Int64Array::from(ids)),
            Arc::new(arrow::array::StringArray::from(payloads)),
        ],
    )
    .expect("build batch");
    let original_bytes = batch_buffer_bytes(&batch);

    let reserved = ReservedBatch::try_new(batch, &pool, "test-s1-vortex").expect("reserve");
    let charged = pool.reserved();
    assert!(charged >= original_bytes);

    let session = vortex::session::VortexSession::default();
    let vortex_array = session
        .arrow()
        .from_arrow_record_batch(reserved.batch.clone(), &schema)
        .expect("convert Arrow batch to Vortex array");
    drop(reserved);

    assert!(
        pool.reserved() >= original_bytes,
        "Vortex array must retain backing memory charge after ReservedBatch drops (reserved={}, expected>={})",
        pool.reserved(),
        original_bytes
    );

    drop(vortex_array);
    assert_eq!(
        pool.reserved(),
        0,
        "pool.reserved() must return to 0 after Vortex drops its array"
    );
}

/// Real uncompressed IPC frames whose column buffers are nonzero-offset
/// slices of one decoded frame allocation must receive a single full
/// backing charge, keep it alive across cursor advance and Vortex handoff,
/// and return to zero on final drop.
#[tokio::test]
async fn r3_same_ipc_backing_is_charged_once() {
    use vortex::VortexSessionDefault as _;
    use vortex::arrow::ArrowSessionExt as _;

    let mut failures: Vec<String> = Vec::new();

    // Real uncompressed Arrow IPC stream with multiple columns (each column
    // buffer is a nonzero-offset slice into the same decoded IPC frame).
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("label", DataType::Utf8, false),
        Field::new("payload", DataType::Utf8, false),
    ]));
    let n = 512_usize;
    let ids: Vec<i64> = (0..i64::try_from(n).expect("n fits i64")).collect();
    let labels: Vec<String> = (0..n)
        .map(|i| format!("lbl-{i:04}-{}", "l".repeat(64)))
        .collect();
    let payloads: Vec<String> = (0..n)
        .map(|i| format!("pay-{i:04}-{}", "p".repeat(128)))
        .collect();
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(ids)),
            Arc::new(StringArray::from(labels)),
            Arc::new(StringArray::from(payloads)),
        ],
    )
    .expect("build multi-column batch");
    let wire = encode_ipc_stream(std::slice::from_ref(&batch), None);

    let pool = bounded_memory_pool(32 << 20);
    let (tx, mut rx) = mpsc::channel(4);
    let config = BulkIngestConfig::default();
    let reader_pool = Arc::clone(&pool);
    let wire_len = wire.len();
    let reader_task = tokio::spawn(async move {
        stream_ipc_to_channel(
            chunked_stream(wire, 4096),
            tx,
            reader_pool,
            &config,
            16,
            CancellationToken::new(),
        )
        .await
    });

    let received = rx.recv().await.expect("decoded IPC batch arrives");
    assert!(rx.recv().await.is_none());
    reader_task
        .await
        .expect("reader joins")
        .expect("uncompressed IPC stream finishes");

    // All column buffers of the single uncompressed RecordBatch share the
    // same decoded IPC frame allocation (<= `wire_len`).
    let live_reserved = pool.reserved();
    let measured_backing = batch_backing_bytes(&received.batch);
    if live_reserved > wire_len {
        failures.push(format!(
            "uncompressed IPC frame charged {live_reserved} bytes (> wire_len {wire_len}), indicating multi-column offset-view overcounting"
        ));
    }
    if measured_backing > wire_len {
        failures.push(format!(
            "batch_backing_bytes reported {measured_backing} bytes (> wire_len {wire_len})"
        ));
    }

    // Cursor-style slice advance + Vortex handoff must retain that exact
    // single charge until Vortex drops its array.
    let (head, tail) = received.split_at(16);
    drop(head);
    if pool.reserved() != live_reserved {
        failures.push(format!(
            "dropping head slice changed reserved bytes from {live_reserved} to {}",
            pool.reserved()
        ));
    }
    let session = vortex::session::VortexSession::default();
    let vortex_array = session
        .arrow()
        .from_arrow_record_batch(tail.batch.clone(), &schema)
        .expect("convert IPC slice to Vortex array");
    drop(tail);
    if pool.reserved() != live_reserved {
        failures.push(format!(
            "Vortex handoff changed reserved bytes from {live_reserved} to {}",
            pool.reserved()
        ));
    }
    drop(vortex_array);
    if pool.reserved() != 0 {
        failures.push(format!(
            "pool.reserved() did not return to 0 after Vortex drop: {}",
            pool.reserved()
        ));
    }

    assert!(
        failures.is_empty(),
        "r3_same_ipc_backing_is_charged_once failures:\n{}",
        failures.join("\n")
    );
}

/// Two explicit nonzero-offset views of the exact same raw Arrow `Buffer`
/// allocation, governed as separate `RecordBatch`es, must receive a single
/// full backing charge, keep it alive until the last view/Vortex array
/// releases it, and return to zero on final drop.
#[test]
fn r3_offset_views_of_one_allocation_are_charged_once() {
    use arrow::array::ArrayDataBuilder;
    use arrow::buffer::Buffer;
    use vortex::VortexSessionDefault as _;
    use vortex::arrow::ArrowSessionExt as _;

    let mut failures: Vec<String> = Vec::new();
    let session = vortex::session::VortexSession::default();
    let backing_len = 256 * 1024_usize;
    let backing_bytes = vec![42_u8; backing_len];
    let backing = Buffer::from_vec(backing_bytes);
    let backing_cap = backing.capacity();
    let view1_buf = backing.slice_with_length(64, 4096);
    let view2_buf = backing.slice_with_length(128 * 1024, 4096);
    drop(backing);

    let view_schema = Arc::new(Schema::new(vec![Field::new("v", DataType::UInt8, false)]));
    let make_view_batch = |buf: Buffer| -> RecordBatch {
        let data = ArrayDataBuilder::new(DataType::UInt8)
            .len(4096)
            .add_buffer(buf)
            .build()
            .expect("view ArrayData");
        RecordBatch::try_new(Arc::clone(&view_schema), vec![make_array(data)])
            .expect("view RecordBatch")
    };
    let batch1 = make_view_batch(view1_buf);
    let batch2 = make_view_batch(view2_buf);

    let combined_measured = batches_backing_bytes(&[batch1.clone(), batch2.clone()]);
    if combined_measured != backing_cap {
        failures.push(format!(
            "batches_backing_bytes across two nonzero-offset views reported {combined_measured}, expected {backing_cap}"
        ));
    }

    let alias_pool = bounded_memory_pool(16 << 20);
    let rb1 = ReservedBatch::try_new(batch1, &alias_pool, "r3-view-1").expect("reserve view1");
    let after_first = alias_pool.reserved();
    if after_first != backing_cap {
        failures.push(format!(
            "first nonzero-offset view charged {after_first}, expected {backing_cap}"
        ));
    }
    let rb2 = ReservedBatch::try_new(batch2, &alias_pool, "r3-view-2").expect("reserve view2");
    let after_second = alias_pool.reserved();
    if after_second != backing_cap {
        failures.push(format!(
            "second nonzero-offset view of same allocation overcharged to {after_second} (expected {backing_cap})"
        ));
    }
    drop(rb1);
    if alias_pool.reserved() != backing_cap {
        failures.push(format!(
            "dropping first view dropped charge to {} instead of keeping {backing_cap} while second view lives",
            alias_pool.reserved()
        ));
    }
    let (rb2_head, rb2_tail) = rb2.split_at(8);
    drop(rb2_head);
    let vortex_view = session
        .arrow()
        .from_arrow_record_batch(rb2_tail.batch.clone(), &view_schema)
        .expect("convert surviving offset view to Vortex");
    drop(rb2_tail);
    if alias_pool.reserved() != backing_cap {
        failures.push(format!(
            "Vortex handoff of second offset view left {} reserved instead of {backing_cap}",
            alias_pool.reserved()
        ));
    }
    drop(vortex_view);
    if alias_pool.reserved() != 0 {
        failures.push(format!(
            "alias_pool.reserved() did not return to 0 after last Vortex view dropped: {}",
            alias_pool.reserved()
        ));
    }

    assert!(
        failures.is_empty(),
        "r3_offset_views_of_one_allocation_are_charged_once failures:\n{}",
        failures.join("\n")
    );
}

/// Verifies that parallel LZ4 `RecordBatch` decoding preserves exact FIFO
/// batch ordering across chunked streams and releases all pool
/// reservations to zero once decoded batches drop.
#[tokio::test]
async fn parallel_lz4_decode_preserves_fifo_order_and_releases_reservations() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("label", DataType::Utf8, false),
    ]));
    let batch_count: i64 = 24;
    let batches: Vec<RecordBatch> = (0..batch_count)
        .map(|seq| {
            let ids: Vec<i64> = (0..128).map(|i| seq * 1_000 + i).collect();
            let labels: Vec<String> = (0..128).map(|i| format!("row-{seq}-{i}")).collect();
            let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(ids)),
                    Arc::new(StringArray::from(label_refs)),
                ],
            )
            .expect("build test batch")
        })
        .collect();

    let wire = encode_ipc_stream(&batches, Some(CompressionType::LZ4_FRAME));
    let pool = bounded_memory_pool(32 << 20);
    let config = BulkIngestConfig::default();
    let (tx, mut rx) = mpsc::channel(4);
    let reader_pool = Arc::clone(&pool);
    let handle = tokio::spawn(async move {
        stream_ipc_to_channel(
            chunked_stream(wire, 1024),
            tx,
            reader_pool,
            &config,
            16,
            CancellationToken::new(),
        )
        .await
    });

    let mut received = Vec::new();
    while let Some(reserved) = rx.recv().await {
        let first_id = reserved
            .batch
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("id column")
            .value(0);
        received.push(first_id);
    }
    let decoded_count = handle
        .await
        .expect("join decoder task")
        .expect("parallel LZ4 decode succeeds");
    assert_eq!(decoded_count, u64::try_from(batch_count).expect("positive"));
    let expected: Vec<i64> = (0..batch_count).map(|seq| seq * 1_000).collect();
    assert_eq!(
        received, expected,
        "parallel decode must preserve exact FIFO order"
    );
    assert_eq!(
        pool.reserved(),
        0,
        "all reservations must release to 0 after parallel LZ4 decode"
    );
}
