//! Background Vortex part sealers, unsorted-chunk sort workers, and
//! deterministic worker-settlement guards for [`BulkIngest`](super::BulkIngest).
//!
//! Owns the direct-to-object-storage [`BifrostVortexWriter`] lifecycle
//! (`open_partition_writer`, `seal_partition_writer`, [`StreamingSealer`]),
//! concurrent in-memory unsorted-chunk workers ([`spawn_unsorted_part_worker`]),
//! and RAII cancellation/join guards ([`WorkerCancelOnAbnormalExit`],
//! [`CancelBridge`], [`SortWorkerGuard`]) that guarantee every background worker
//! settles and releases all `MemoryPool` reservations before uncommitted
//! object cleanup runs.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use iceberg::spec::{DataFile, DataFileBuilder};
use object_store::{ObjectStore, ObjectStoreExt as _};
use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::catalog::PhysicalPartition;
use crate::contracts::ScribeError;
use crate::scribe::parquet_writer::RemoteObjectSink;
use crate::vortex::evidence::iceberg_data_file;
use crate::vortex::{
    BULK_ROW_BLOCK_SIZE, BifrostVortexWriter, VORTEX_EXTENSION, VortexWriterOptions,
};

use super::BulkIngestError;
use super::cluster_sort::SortKeySpec;
use super::ipc::ReservedBatch;
use super::writer::BulkWriterParams;

/// Bounded channel depth feeding one background [`StreamingSealer`] worker.
const SEALER_CHANNEL_CAPACITY: usize = 16;

/// Slice row count used when rolling unsorted sorted parts under small test
/// roll thresholds (`< 1 MiB`), allowing multi-part rolling on compact fixtures
/// while production loads slice at [`BULK_ROW_BLOCK_SIZE`] (`65,536` rows).
const SMALL_ROLL_SLICE_ROWS: usize = 4_096;

/// Completed file result returned by a background [`StreamingSealer`] worker.
pub(crate) type SealerOutcome = Result<(PhysicalPartition, u32, DataFile, u64), BulkIngestError>;

/// Completed part list returned by one concurrent unsorted-chunk sort worker.
pub(crate) type SortPartOutcome =
    Result<Vec<(PhysicalPartition, u32, DataFile, u64)>, BulkIngestError>;

/// One active partition's open [`BifrostVortexWriter`] and metadata.
pub(crate) struct OpenPartitionWriter {
    /// Iceberg URI of the object being written.
    uri: String,
    /// Stamped logical Arrow schema (with Iceberg field IDs).
    schema: arrow::datatypes::SchemaRef,
    /// Streaming Vortex writer over a direct multipart [`RemoteObjectSink`].
    writer: BifrostVortexWriter<RemoteObjectSink>,
    /// Rows written to this open file so far.
    rows: u64,
}

/// Asynchronous background handle to one active [`BifrostVortexWriter`] thread.
///
/// Dropping `tx` signals EOF and triggers background sealing (`writer.finish()`,
/// `sink.complete()`, `seal.verify()`, and Iceberg `DataFile` construction)
/// while the coordinator immediately continues feeding the next file.
pub(crate) struct StreamingSealer {
    /// Bounded channel carrying memory-reserved batches into the sealer thread.
    pub(crate) tx: std::sync::mpsc::SyncSender<ReservedBatch>,
    /// Latest `writer.estimated_size()` published by the sealer thread.
    pub(crate) estimated_bytes: Arc<AtomicU64>,
    /// Uncompressed bytes currently queued in `tx` ahead of the sealer thread's
    /// first `estimated_size()` update.
    pub(crate) queued_bytes: Arc<AtomicU64>,
    /// Join handle for the background sealer thread.
    pub(crate) handle: std::thread::JoinHandle<SealerOutcome>,
}

/// RAII guard that immediately signals cancellation to sibling workers and
/// the parent request token if a background worker exits with `Err` or unwinds
/// via panic.
pub(crate) struct WorkerCancelOnAbnormalExit {
    /// Parent request cancellation token signalled on error or panic.
    pub(crate) parent_cancel: CancellationToken,
    /// Optional shared sort-worker atomic cancellation flag.
    pub(crate) worker_cancel: Option<Arc<AtomicBool>>,
    /// Set to `true` only when the worker completes normally with `Ok`.
    pub(crate) completed_ok: bool,
}

impl Drop for WorkerCancelOnAbnormalExit {
    fn drop(&mut self) {
        if !self.completed_ok {
            if let Some(flag) = &self.worker_cancel {
                flag.store(true, Ordering::Release);
            }
            self.parent_cancel.cancel();
        }
    }
}

/// Bridges an async [`CancellationToken`] into a lock-free [`AtomicBool`]
/// polled by synchronous worker loops so external cancellation wakes blocked
/// worker joins promptly.
pub(crate) struct CancelBridge {
    /// Background watcher aborted when the guarded scope exits.
    watcher: tokio::task::JoinHandle<()>,
}

impl CancelBridge {
    /// Spawns a cancellation watcher on `runtime` forwarding `token` into an
    /// existing `flag`.
    pub(crate) fn attach(
        token: CancellationToken,
        flag: Arc<AtomicBool>,
        runtime: &tokio::runtime::Handle,
    ) -> Self {
        if token.is_cancelled() {
            flag.store(true, Ordering::Release);
        }
        let flag_writer = Arc::clone(&flag);
        let watcher = runtime.spawn(async move {
            token.cancelled().await;
            flag_writer.store(true, Ordering::Release);
        });
        Self { watcher }
    }
}

impl Drop for CancelBridge {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

/// RAII cancellation-and-join guard for concurrent unsorted-chunk sort workers.
///
/// Guarantees that on any error, panic, or early return, every spawned sibling
/// sort worker is signalled via `cancel` (and `parent_cancel`) and joined to
/// completion before `run_bulk_writer` returns or the caller runs uncommitted
/// object cleanup.
pub(crate) struct SortWorkerGuard {
    /// Shared cancellation flag polled inside sort/write loops.
    cancel: Arc<AtomicBool>,
    /// Parent request cancellation token also cancelled on abnormal teardown.
    parent_cancel: CancellationToken,
    /// Optional async-to-atomic bridge propagating external cancellation while
    /// joins are blocked.
    _cancel_bridge: Option<CancelBridge>,
    /// In-flight concurrent unsorted-part worker handles not yet harvested.
    handles: Vec<std::thread::JoinHandle<SortPartOutcome>>,
}

impl SortWorkerGuard {
    /// Creates an empty [`SortWorkerGuard`] bound to `parent_cancel`.
    #[cfg(test)]
    pub(crate) fn new(parent_cancel: CancellationToken) -> Self {
        Self {
            cancel: Arc::new(AtomicBool::new(parent_cancel.is_cancelled())),
            parent_cancel,
            _cancel_bridge: None,
            handles: Vec::new(),
        }
    }

    /// Creates an empty [`SortWorkerGuard`] bound to `parent_cancel` with an
    /// active runtime bridge so external cancellation flips `cancel` promptly.
    pub(crate) fn with_runtime(
        parent_cancel: CancellationToken,
        runtime: &tokio::runtime::Handle,
    ) -> Self {
        let cancel = Arc::new(AtomicBool::new(parent_cancel.is_cancelled()));
        let bridge = CancelBridge::attach(parent_cancel.clone(), Arc::clone(&cancel), runtime);
        Self {
            cancel,
            parent_cancel,
            _cancel_bridge: Some(bridge),
            handles: Vec::new(),
        }
    }

    /// Returns a cloned handle to the shared worker cancellation flag.
    pub(crate) fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    /// Registers one spawned unsorted-part worker handle under this guard.
    pub(crate) fn push(&mut self, handle: std::thread::JoinHandle<SortPartOutcome>) {
        self.handles.push(handle);
    }

    /// Returns the number of currently unharvested worker handles.
    pub(crate) fn len(&self) -> usize {
        self.handles.len()
    }

    /// Reaps any already-completed worker handles without blocking.
    ///
    /// If any completed worker failed or panicked, cancels and joins every
    /// remaining sibling worker before propagating the error.
    ///
    /// # Errors
    ///
    /// Propagates the failed worker's [`BulkIngestError`] or returns
    /// [`BulkIngestError::Internal`] if a worker thread panicked.
    pub(crate) fn collect_finished(&mut self) -> SortPartOutcome {
        let mut collected = Vec::new();
        let mut idx = 0_usize;
        while idx < self.handles.len() {
            if self.handles[idx].is_finished() {
                let handle = self.handles.remove(idx);
                match handle.join() {
                    Ok(Ok(parts)) => collected.extend(parts),
                    Ok(Err(error)) => {
                        self.cancel_and_join_all();
                        return Err(error);
                    }
                    Err(_) => {
                        self.cancel_and_join_all();
                        return Err(BulkIngestError::Internal {
                            detail: "bulk unsorted-part worker thread panicked".to_owned(),
                        });
                    }
                }
            } else {
                idx += 1;
            }
        }
        Ok(collected)
    }

    /// Joins the oldest in-flight worker handle and returns its sealed parts.
    ///
    /// If the worker returns an error or panics, immediately sets the shared
    /// cancellation flag and joins every remaining sibling worker before
    /// returning the error.
    ///
    /// # Errors
    ///
    /// Propagates the worker's [`BulkIngestError`] or returns
    /// [`BulkIngestError::Internal`] if the worker thread panicked.
    pub(crate) fn join_oldest(&mut self) -> SortPartOutcome {
        let handle = self.handles.remove(0);
        match handle.join() {
            Ok(Ok(parts)) => Ok(parts),
            Ok(Err(error)) => {
                self.cancel_and_join_all();
                Err(error)
            }
            Err(_) => {
                self.cancel_and_join_all();
                Err(BulkIngestError::Internal {
                    detail: "bulk unsorted-part worker thread panicked".to_owned(),
                })
            }
        }
    }

    /// Signals cancellation and joins every remaining worker thread.
    pub(crate) fn cancel_and_join_all(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.parent_cancel.cancel();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for SortWorkerGuard {
    fn drop(&mut self) {
        if !self.handles.is_empty() {
            self.cancel_and_join_all();
        }
    }
}

/// Inputs for spawning one concurrent unsorted-chunk sort and Vortex part
/// sealer worker thread.
pub(crate) struct UnsortedPartWorkerArgs {
    /// Shared bulk writer parameters.
    pub(crate) params: Arc<BulkWriterParams>,
    /// Target physical partition.
    pub(crate) partition: PhysicalPartition,
    /// Shared per-partition atomic ordinal generator for collision-free file
    /// paths across concurrent workers.
    pub(crate) ordinal_counter: Arc<AtomicU32>,
    /// Stamped Arrow schema of the partition.
    pub(crate) schema: arrow::datatypes::SchemaRef,
    /// Thread-local sort specification.
    pub(crate) spec: SortKeySpec,
    /// Memory-reserved unsorted batches admitted for this chunk.
    pub(crate) chunks: Vec<ReservedBatch>,
    /// Part rolling threshold in bytes.
    pub(crate) roll_target_bytes: u64,
    /// Shared cancellation flag owned by [`SortWorkerGuard`].
    pub(crate) worker_cancel: Arc<AtomicBool>,
}

/// Spawns one background [`StreamingSealer`] worker for `(partition, ordinal)`.
///
/// Each [`ReservedBatch`] sent over the sealer channel retains its
/// `MemoryPool` reservation until the sealer thread finishes encoding it and
/// drops it.
///
/// # Errors
///
/// Returns [`BulkIngestError`] if spawning the sealer thread or opening the
/// underlying Vortex writer / multipart sink fails.
pub(crate) fn spawn_streaming_sealer(
    params: Arc<BulkWriterParams>,
    partition: PhysicalPartition,
    ordinal: u32,
    schema: arrow::datatypes::SchemaRef,
) -> Result<StreamingSealer, BulkIngestError> {
    let (open_tx, open_rx) = std::sync::mpsc::sync_channel::<Result<(), BulkIngestError>>(1);
    let (tx, rx) = std::sync::mpsc::sync_channel::<ReservedBatch>(SEALER_CHANNEL_CAPACITY);
    let estimated_bytes = Arc::new(AtomicU64::new(0));
    let est_writer = Arc::clone(&estimated_bytes);
    let queued_bytes = Arc::new(AtomicU64::new(0));
    let queued_writer = Arc::clone(&queued_bytes);
    let handle = std::thread::Builder::new()
        .name(format!("bifrost-sealer-{ordinal}"))
        .spawn(move || {
            let mut open_writer =
                match open_partition_writer(&params, &partition, ordinal, schema, true) {
                    Ok(writer) => {
                        let _ = open_tx.send(Ok(()));
                        writer
                    }
                    Err(error) => {
                        let _ = open_tx.send(Err(error));
                        return Err(BulkIngestError::Internal {
                            detail: "sealer open failed".to_owned(),
                        });
                    }
                };
            // Arm abnormal-exit cancellation only AFTER `open_partition_writer`
            // succeeds so recoverable `CapacityExceeded` backpressure during
            // `open_with_pool` (handled by draining `sealing_handles`) never
            // cancels `params.cancel`.
            let mut abnormal_guard = WorkerCancelOnAbnormalExit {
                parent_cancel: params.cancel.clone(),
                worker_cancel: None,
                completed_ok: false,
            };
            while let Ok(reserved) = rx.recv() {
                if params.cancel.is_cancelled() {
                    return Err(BulkIngestError::ShuttingDown);
                }
                let batch_rows = u64::try_from(reserved.batch.num_rows()).unwrap_or(u64::MAX);
                let batch_bytes =
                    u64::try_from(reserved.batch.get_array_memory_size()).unwrap_or(u64::MAX);
                open_writer.writer.write(&reserved.batch).map_err(|error| {
                    BulkIngestError::Internal {
                        detail: format!("Vortex encode failed for {}: {error}", params.table_fqn),
                    }
                })?;
                drop(reserved);
                open_writer.rows = open_writer.rows.saturating_add(batch_rows);
                est_writer.store(open_writer.writer.estimated_size(), Ordering::Release);
                queued_writer.fetch_sub(batch_bytes, Ordering::AcqRel);
            }
            if params.cancel.is_cancelled() {
                return Err(BulkIngestError::ShuttingDown);
            }
            let (data_file, file_size) = seal_partition_writer(&params, &partition, open_writer)?;
            abnormal_guard.completed_ok = true;
            Ok((partition, ordinal, data_file, file_size))
        })
        .map_err(|error| BulkIngestError::Internal {
            detail: format!("spawn bulk Vortex sealer thread: {error}"),
        })?;
    match open_rx.recv() {
        Ok(Ok(())) => Ok(StreamingSealer {
            tx,
            estimated_bytes,
            queued_bytes,
            handle,
        }),
        Ok(Err(error)) => {
            drop(tx);
            let _ = handle.join();
            Err(error)
        }
        Err(_) => {
            drop(tx);
            let _ = handle.join();
            Err(BulkIngestError::Internal {
                detail: "bulk Vortex sealer thread exited before opening writer".to_owned(),
            })
        }
    }
}

/// Returns the row count each sorted slice is written in: small slices under a
/// sub-MiB roll target so parts roll close to it, full row blocks otherwise.
fn roll_slice_rows(roll_target_bytes: u64) -> usize {
    if roll_target_bytes < (1 << 20) {
        SMALL_ROLL_SLICE_ROWS
    } else {
        BULK_ROW_BLOCK_SIZE
    }
}

/// Spawns one concurrent worker that sorts `args.chunks` in memory via
/// [`SortKeySpec::concat_and_sort_batches_reserved`] and streams the sorted
/// result directly into one or more independently sorted immutable Vortex parts
/// (zero `/tmp` spill).
///
/// # Errors
///
/// Returns [`BulkIngestError::Internal`] if the OS thread cannot be spawned.
pub(crate) fn spawn_unsorted_part_worker(
    args: UnsortedPartWorkerArgs,
) -> Result<std::thread::JoinHandle<SortPartOutcome>, BulkIngestError> {
    let UnsortedPartWorkerArgs {
        params,
        partition,
        ordinal_counter,
        schema,
        spec,
        chunks,
        roll_target_bytes,
        worker_cancel,
    } = args;
    std::thread::Builder::new()
        .name("bifrost-sort-part".to_owned())
        .spawn(move || {
            let mut abnormal_guard = WorkerCancelOnAbnormalExit {
                parent_cancel: params.cancel.clone(),
                worker_cancel: Some(Arc::clone(&worker_cancel)),
                completed_ok: false,
            };

            if worker_cancel.load(Ordering::Acquire) || params.cancel.is_cancelled() {
                return Err(BulkIngestError::ShuttingDown);
            }

            let Some(mut remaining) =
                spec.concat_and_sort_batches_reserved(&schema, chunks, &params.memory_pool)?
            else {
                abnormal_guard.completed_ok = true;
                return Ok(Vec::new());
            };

            let slice_rows = roll_slice_rows(roll_target_bytes);
            let mut open_writer: Option<(u32, OpenPartitionWriter)> = None;
            let mut written_uncompressed: u64 = 0;
            let mut results = Vec::new();

            while remaining.batch.num_rows() > 0 {
                if worker_cancel.load(Ordering::Acquire) || params.cancel.is_cancelled() {
                    worker_cancel.store(true, Ordering::Release);
                    return Err(BulkIngestError::ShuttingDown);
                }

                let (chunk, rest) = if remaining.batch.num_rows() > slice_rows {
                    let (head, tail) = remaining.split_at(slice_rows);
                    (head, Some(tail))
                } else {
                    (remaining, None)
                };

                let (_, entry) = if let Some(existing) = open_writer.as_mut() {
                    existing
                } else {
                    let ordinal = ordinal_counter.fetch_add(1, Ordering::Relaxed);
                    let opened = open_partition_writer(
                        &params,
                        &partition,
                        ordinal,
                        Arc::clone(&schema),
                        true,
                    )?;
                    open_writer.insert((ordinal, opened))
                };

                let chunk_rows = u64::try_from(chunk.batch.num_rows()).unwrap_or(u64::MAX);
                let chunk_bytes =
                    u64::try_from(chunk.batch.get_array_memory_size()).unwrap_or(u64::MAX);
                entry
                    .writer
                    .write(&chunk.batch)
                    .map_err(|error| BulkIngestError::Internal {
                        detail: format!("Vortex encode failed for {}: {error}", params.table_fqn),
                    })?;
                drop(chunk);
                entry.rows = entry.rows.saturating_add(chunk_rows);
                written_uncompressed = written_uncompressed.saturating_add(chunk_bytes);

                let est = entry.writer.estimated_size();
                let effective = if est > 0 { est } else { written_uncompressed };
                if rest.is_some()
                    && effective >= roll_target_bytes
                    && let Some((ordinal, writer)) = open_writer.take()
                {
                    if worker_cancel.load(Ordering::Acquire) || params.cancel.is_cancelled() {
                        return Err(BulkIngestError::ShuttingDown);
                    }
                    let (data_file, file_size) =
                        seal_partition_writer(&params, &partition, writer)?;
                    results.push((partition.clone(), ordinal, data_file, file_size));
                    written_uncompressed = 0;
                }

                match rest {
                    Some(tail) => remaining = tail,
                    None => break,
                }
            }

            if let Some((ordinal, writer)) = open_writer.take() {
                if worker_cancel.load(Ordering::Acquire) || params.cancel.is_cancelled() {
                    return Err(BulkIngestError::ShuttingDown);
                }
                let (data_file, file_size) = seal_partition_writer(&params, &partition, writer)?;
                results.push((partition, ordinal, data_file, file_size));
            }

            abnormal_guard.completed_ok = true;
            Ok(results)
        })
        .map_err(|error| BulkIngestError::Internal {
            detail: format!("spawn bulk unsorted-part worker thread: {error}"),
        })
}

/// Builds the Iceberg URI for one bulk-load Vortex data file:
/// `{table_location}/data/bulk/{table_version}/{bulk_op_id}/{partition_segment}/{ordinal:05}-{file_uuid}.vortex`.
#[must_use]
pub(crate) fn bulk_object_uri(
    table_location: &str,
    table_version: wyrd_spec::vala::ids::TableVersion,
    bulk_op_id: Uuid,
    partition: &PhysicalPartition,
    ordinal: u32,
    file_uuid: Uuid,
) -> String {
    let base = table_location.trim_end_matches('/');
    let time_segment = partition.time().as_path_components();
    if partition.values().is_empty() {
        format!(
            "{base}/data/bulk/{}/{bulk_op_id}/{time_segment}/{ordinal:05}-{file_uuid}.{VORTEX_EXTENSION}",
            table_version.get()
        )
    } else {
        let dim_hash = Sha256::digest(partition.dimension_bytes());
        let dim_hex = hex::encode(&dim_hash[..8]);
        format!(
            "{base}/data/bulk/{}/{bulk_op_id}/{time_segment}/dims={dim_hex}/{ordinal:05}-{file_uuid}.{VORTEX_EXTENSION}",
            table_version.get()
        )
    }
}

/// Opens a new [`OpenPartitionWriter`] streaming directly to object storage via
/// [`RemoteObjectSink`].
///
/// # Errors
///
/// Returns [`BulkIngestError::CapacityExceeded`] when the memory pool cannot
/// reserve multipart upload buffers, or [`BulkIngestError::Internal`] when the
/// object key or Vortex writer cannot be opened.
pub(crate) fn open_partition_writer(
    params: &BulkWriterParams,
    partition: &PhysicalPartition,
    ordinal: u32,
    schema: arrow::datatypes::SchemaRef,
    parallel_encode: bool,
) -> Result<OpenPartitionWriter, BulkIngestError> {
    let file_uuid = Uuid::now_v7();
    let uri = bulk_object_uri(
        &params.table_location,
        params.definition.table_version,
        params.bulk_op_id,
        partition,
        ordinal,
        file_uuid,
    );
    let object_key = relativize_uri(&params.warehouse_prefix, &uri)?;
    let sink = RemoteObjectSink::open_with_pool(
        Arc::clone(&params.objects),
        params.runtime.clone(),
        &object_key,
        &params.memory_pool,
    )
    .map_err(|error| map_scribe_error(&params.table_fqn, error))?;

    // Track the invocation-owned object key BEFORE `complete()` so that even
    // if `complete()` lands in object storage and the subsequent `HEAD`
    // verification fails, confirmed pre-commit cleanup still deletes it.
    if let Ok(mut guard) = params.uploaded_keys.lock() {
        guard.push(object_key);
    }

    let sort_key_names: Vec<String> = params
        .definition
        .layout
        .sort_keys()
        .iter()
        .map(|k| k.column.clone())
        .collect();
    let writer = BifrostVortexWriter::try_new_with_options_and_encode_workers(
        sink,
        schema.as_ref(),
        &uri,
        VortexWriterOptions {
            time_column: Some(params.definition.layout.time_column()),
            sort_keys: &sort_key_names,
            bloom_columns: params.definition.layout.bloom_columns(),
            row_block_size: Some(BULK_ROW_BLOCK_SIZE),
            compression_preset: None,
            parallel_encode,
            shared_onpair_parsers: None,
            two_layer_compact: true,
        },
        params.effective_cpu,
    )
    .map_err(|error| BulkIngestError::Internal {
        detail: format!("open BifrostVortexWriter for {}: {error}", params.table_fqn),
    })?;

    Ok(OpenPartitionWriter {
        uri,
        schema,
        writer,
        rows: 0,
    })
}

/// Seals `open_writer`, completes its multipart upload, verifies the Vortex
/// seal, and builds its Iceberg [`DataFile`] stamped with `sort_order_id`.
///
/// # Errors
///
/// Returns [`BulkIngestError::Internal`] when Vortex finalization, multipart
/// completion, or Iceberg `DataFile` construction fails.
pub(crate) fn seal_partition_writer(
    params: &BulkWriterParams,
    partition: &PhysicalPartition,
    open_writer: OpenPartitionWriter,
) -> Result<(DataFile, u64), BulkIngestError> {
    let OpenPartitionWriter {
        uri,
        schema,
        writer,
        ..
    } = open_writer;
    let (summary, seal, mut sink) =
        writer
            .finish(params.tenant, None)
            .map_err(|error| BulkIngestError::Internal {
                detail: format!("seal Vortex bulk file {uri}: {error}"),
            })?;
    let (_checksum, file_size) = sink
        .complete()
        .map_err(|error| map_scribe_error(&params.table_fqn, error))?;
    if file_size == 0 {
        return Err(BulkIngestError::Internal {
            detail: format!("sealed Vortex bulk file {uri} is empty"),
        });
    }
    seal.verify(&uri, schema.as_ref())
        .map_err(|error| BulkIngestError::Internal {
            detail: format!("Vortex seal verification failed for {uri}: {error}"),
        })?;

    let base_df =
        iceberg_data_file(schema.as_ref(), summary.footer(), &uri, file_size).map_err(|error| {
            BulkIngestError::Internal {
                detail: format!("build Iceberg DataFile for {uri}: {error}"),
            }
        })?;

    let mut builder = DataFileBuilder::default();
    builder
        .content(base_df.content_type())
        .file_path(base_df.file_path().to_owned())
        .file_format(base_df.file_format())
        .partition(partition.iceberg_struct())
        .record_count(base_df.record_count())
        .file_size_in_bytes(base_df.file_size_in_bytes())
        .column_sizes(base_df.column_sizes().clone())
        .value_counts(base_df.value_counts().clone())
        .null_value_counts(base_df.null_value_counts().clone())
        .lower_bounds(base_df.lower_bounds().clone())
        .upper_bounds(base_df.upper_bounds().clone())
        .split_offsets(None)
        .partition_spec_id(params.definition.spec_id)
        .sort_order_id(params.definition.sort_order_id);
    let data_file = builder.build().map_err(|error| BulkIngestError::Internal {
        detail: format!("finalize Iceberg DataFile for {uri}: {error}"),
    })?;
    Ok((data_file, file_size))
}

/// Strips `warehouse_prefix` from `uri` to obtain the object-store-relative key.
///
/// # Errors
///
/// Returns [`BulkIngestError::Internal`] when `uri` does not lie beneath
/// `warehouse_prefix`.
pub(crate) fn relativize_uri(warehouse_prefix: &str, uri: &str) -> Result<String, BulkIngestError> {
    let trimmed = warehouse_prefix.trim_end_matches('/');
    let relative = uri
        .strip_prefix(trimmed)
        .and_then(|rest| rest.strip_prefix('/'))
        .ok_or_else(|| BulkIngestError::Internal {
            detail: format!("bulk object URI {uri} is outside warehouse {trimmed}"),
        })?;
    Ok(relative.to_owned())
}

/// Deletes every object key in `keys` from `objects`, logging warnings on
/// individual deletion errors without failing the caller.
pub(crate) async fn cleanup_uncommitted_objects(objects: Arc<dyn ObjectStore>, keys: Vec<String>) {
    for key in keys {
        let path = object_store::path::Path::from(key.as_str());
        match objects.delete(&path).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => {}
            Err(error) => {
                tracing::warn!(
                    object_key = %key,
                    error = %error,
                    "failed to delete uncommitted bulk-load object"
                );
            }
        }
    }
}

/// Maps a [`ScribeError`] from reused schema/stamping/sink helpers into
/// [`BulkIngestError`].
pub(crate) fn map_scribe_error(table_fqn: &str, error: ScribeError) -> BulkIngestError {
    match error {
        ScribeError::IngestBusy { .. } => BulkIngestError::CapacityExceeded {
            detail: format!("bulk load memory capacity exceeded for {table_fqn}"),
        },
        ScribeError::PayloadTooLarge { bytes, limit }
        | ScribeError::DecodedPayloadTooLarge { bytes, limit } => {
            BulkIngestError::PayloadTooLarge { bytes, limit }
        }
        ScribeError::FingerprintMismatch { .. } => BulkIngestError::SchemaMismatch {
            table: table_fqn.to_owned(),
        },
        ScribeError::InvalidFrame => BulkIngestError::InvalidStream {
            detail: format!("invalid Arrow IPC batch for {table_fqn}"),
        },
        ScribeError::ContractViolation(bifrost_error) => {
            BulkIngestError::ContractViolation(bifrost_error)
        }
        other => BulkIngestError::Internal {
            detail: format!("bulk load writer error for {table_fqn}: {other}"),
        },
    }
}
