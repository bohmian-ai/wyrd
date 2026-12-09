//! Synchronous `spawn_blocking` Vortex writer pipeline for Bifrost bulk load.
//!
//! Consumes memory-reserved batches from the bounded IPC channel, enforces
//! caller-column / managed-column rules, conforms to the pinned table
//! definition's Iceberg schema, stamps all `MANAGED_COLUMNS` with one
//! `PostgreSQL`-anchored `wyrd_ingested_at` instant, splits rows by
//! [`PhysicalPartition`], and streams each partition through **1
//! `BifrostVortexWriter<RemoteObjectSink>` per active physical partition**
//! directly to object storage (zero `SpillWriteSink` disk I/O), rolling files
//! sequentially at `target_file_size_bytes * 7 / 8`.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arrow::array::RecordBatch;
use arrow::compute::take;
use datafusion::execution::memory_pool::{MemoryPool, MemoryReservation};
use iceberg::spec::{DataFile, DataFileBuilder};
use object_store::{ObjectStore, ObjectStoreExt as _};
use sha2::{Digest as _, Sha256};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_spec::auth::Attribution;
use wyrd_spec::ids::{CardUid, DataTenantId};
use wyrd_spec::request_id::RequestId;

use crate::catalog::{PhysicalPartition, TableDefinition};
use crate::contracts::{ScribeError, StampedAttribution};
use crate::scribe::execution_lanes::{
    ConformPlan, DecodeContext, enforce_dynamic_variants, stamp_correlation_columns,
};
use crate::scribe::parquet_writer::RemoteObjectSink;
use crate::tables::managed_columns::is_reserved_column;
use crate::vortex::evidence::iceberg_data_file;
use crate::vortex::{
    BULK_ROW_BLOCK_SIZE, BifrostVortexWriter, VORTEX_EXTENSION, VortexWriterOptions,
};

use super::BulkIngestError;
use super::cluster_sort::{
    BatchOrder, KeyRangeShard, OverlapMergeInput, PartitionFinishPlan, PartitionSortBuffer,
    ReservedKey, SPILL_BLOCK_ROWS, SortKeySpec, SpilledBlockRun, VortexMergeInput, merge_key_range,
    merge_overlap_inputs, scaled_sort_budgets,
};
use super::ipc::{
    ReservedBatch, batch_buffer_bytes, govern_batch_preserving_governed_columns, reserve_pool_bytes,
};

/// Computes the sequential file-rolling threshold (`target * 7 / 8`), keeping
/// full-sized bulk files safely above Forge's `75%` small-file threshold while
/// targeting `~1.75 GiB` on Forge's `2 GiB` default.
#[must_use]
pub(crate) const fn roll_target_bytes(target_file_size_bytes: u64) -> u64 {
    let scaled = (target_file_size_bytes / 8)
        .saturating_mul(7)
        .saturating_add((target_file_size_bytes % 8).saturating_mul(7) / 8);
    if scaled == 0 { 1 } else { scaled }
}

/// Returns `true` when `definition` requires active sort verification /
/// run-merge sorting (non-empty `sort_keys` other than a single constant
/// `wyrd_ingested_at` key).
#[must_use]
fn requires_active_sort(definition: &TableDefinition) -> bool {
    let sort_keys = definition.layout.sort_keys();
    !(sort_keys.is_empty()
        || (sort_keys.len() == 1 && sort_keys[0].column == wyrd_spec::vala::WYRD_INGESTED_AT))
}

/// Validates that `definition` satisfies bulk-load physical policy rules.
///
/// Bulk load honors declared `sort_keys` (verifying already-sorted streams in
/// `O(N)` or sorting unsorted streams via bounded-memory run merges) and
/// custom `time_column` declarations, refusing only sort keys whose column is
/// absent from the pinned table schema.
///
/// # Errors
///
/// Returns [`BulkIngestError::UnsupportedPolicy`] when a declared sort key
/// column is missing from `definition.schema`.
pub(crate) fn validate_bulk_table_policy(
    table_fqn: &str,
    definition: &TableDefinition,
) -> Result<(), BulkIngestError> {
    for key in definition.layout.sort_keys() {
        if definition.schema.field_by_name(&key.column).is_none() {
            return Err(BulkIngestError::UnsupportedPolicy {
                table: table_fqn.to_owned(),
                detail: format!("sort key column '{}' not found in table schema", key.column),
            });
        }
    }
    Ok(())
}

/// Rejects duplicate column names and any caller-supplied `wyrd_*` or managed
/// column name before schema conformance or stamping.
///
/// # Errors
///
/// Returns [`BulkIngestError::InvalidStream`] for duplicate column names and
/// [`BulkIngestError::ReservedColumn`] for any `wyrd_*` or managed column.
pub(crate) fn reject_caller_reserved_columns(
    schema: &arrow::datatypes::Schema,
) -> Result<(), BulkIngestError> {
    let mut seen = HashSet::with_capacity(schema.fields().len());
    for field in schema.fields() {
        let name = field.name().as_str();
        if !seen.insert(name) {
            return Err(BulkIngestError::InvalidStream {
                detail: format!("duplicate column name in Arrow IPC batch: {name}"),
            });
        }
        if is_reserved_column(name) {
            return Err(BulkIngestError::ReservedColumn {
                column: name.to_owned(),
            });
        }
    }
    Ok(())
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

/// Inputs required by [`run_bulk_writer`] on its `spawn_blocking` thread.
pub(crate) struct BulkWriterParams {
    /// Authenticated tenant owning the destination table.
    pub(crate) tenant: DataTenantId,
    /// Canonical `<namespace>.<name>` of the destination table.
    pub(crate) table_fqn: String,
    /// Absolute Iceberg table location URI.
    pub(crate) table_location: String,
    /// Warehouse prefix stripped to turn Iceberg URIs into object-store keys.
    pub(crate) warehouse_prefix: String,
    /// Pinned table definition (schema, field IDs, partition spec, Bloom).
    pub(crate) definition: Arc<TableDefinition>,
    /// Caller-supplied idempotency key for object paths.
    pub(crate) bulk_op_id: Uuid,
    /// Verified subject/actor attribution stamped into managed columns.
    pub(crate) attribution: Attribution,
    /// Optional verified workload Service release Card UID.
    pub(crate) workload: Option<CardUid>,
    /// Request ID stamped into `wyrd_request_id`.
    pub(crate) request_id: RequestId,
    /// `PostgreSQL`-anchored admission instant stamped once as `wyrd_ingested_at`.
    pub(crate) receipt_micros: i64,
    /// Rolling threshold (`target_file_size_bytes * 7 / 8`).
    pub(crate) roll_target_bytes: u64,
    /// Maximum number of simultaneously open physical partition writers.
    pub(crate) max_open_partitions: usize,
    /// Object store receiving direct multipart uploads.
    pub(crate) objects: Arc<dyn ObjectStore>,
    /// Tokio runtime handle used by [`RemoteObjectSink`] for multipart parts.
    pub(crate) runtime: tokio::runtime::Handle,
    /// Shared memory pool governing [`RemoteObjectSink`] part buffers.
    pub(crate) memory_pool: Arc<dyn MemoryPool>,
    /// Shared list of uploaded object keys (relative to warehouse) for
    /// immediate cleanup on error or client disconnect.
    pub(crate) uploaded_keys: Arc<Mutex<Vec<String>>>,
    /// Cancellation token signalling shutdown or reader abort.
    pub(crate) cancel: CancellationToken,
    /// Effective CPU budget from [`crate::resources::BifrostRuntimeResources`]
    /// governing concurrent Vortex sealers and background spill workers.
    pub(crate) effective_cpu: usize,
}

/// Output produced by a completed [`run_bulk_writer`] run.
#[derive(Debug)]
pub(crate) struct BulkWriteOutput {
    /// Sealed Iceberg `DataFile` descriptors ready for `fast_append`.
    pub(crate) data_files: Vec<DataFile>,
    /// Total rows written across all data files.
    pub(crate) rows_loaded: u64,
    /// Total encoded bytes written across all data files.
    pub(crate) bytes_written: u64,
}

/// Bounded channel depth feeding one background [`StreamingSealer`] worker.
const SEALER_CHANNEL_CAPACITY: usize = 16;

/// Bounded channel depth decoupling `merge_key_range` from
/// `BifrostVortexWriter::write` inside each parallel merge sealer shard.
const MERGE_TO_VORTEX_CHANNEL_CAPACITY: usize = 2;

/// Returns the `effective_cpu`-scaled concurrent Vortex file sealer count
/// (`(effective_cpu / 2).max(2)`).
#[must_use]
fn max_concurrent_sealers(effective_cpu: usize) -> usize {
    (effective_cpu.max(1) / 2).max(2)
}

/// Completed file result returned by a background Vortex sealer worker.
type SealerOutcome = Result<(PhysicalPartition, u32, DataFile, u64), BulkIngestError>;

/// Completed file result returned by a parallel key-range merge sealer worker.
type MergeSealerOutcome = Result<Option<(PhysicalPartition, u32, DataFile, u64)>, BulkIngestError>;

/// One active partition's open [`BifrostVortexWriter`] and metadata.
struct OpenPartitionWriter {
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
struct StreamingSealer {
    /// Bounded channel carrying memory-reserved batches into the sealer thread.
    tx: std::sync::mpsc::SyncSender<ReservedBatch>,
    /// Latest `writer.estimated_size()` published by the sealer thread.
    estimated_bytes: Arc<AtomicU64>,
    /// Uncompressed bytes currently queued in `tx` ahead of the sealer thread's
    /// first `estimated_size()` update.
    queued_bytes: Arc<AtomicU64>,
    /// Join handle for the background sealer thread.
    handle: std::thread::JoinHandle<SealerOutcome>,
}

/// RAII guard that immediately signals cancellation to sibling workers and
/// the parent request token if a background worker exits with `Err` or unwinds
/// via panic.
struct WorkerCancelOnAbnormalExit {
    /// Parent request cancellation token signalled on error or panic.
    parent_cancel: CancellationToken,
    /// Optional shared merge-worker atomic cancellation flag.
    worker_cancel: Option<Arc<AtomicBool>>,
    /// Set to `true` only when the worker completes normally with `Ok`.
    completed_ok: bool,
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
/// polled by synchronous merge loops so external cancellation wakes blocked
/// worker joins promptly.
struct CancelBridge {
    /// Shared flag flipped to `true` when the parent token cancels.
    flag: Arc<AtomicBool>,
    /// Background watcher aborted when the guarded scope exits.
    watcher: tokio::task::JoinHandle<()>,
}

impl CancelBridge {
    /// Spawns a cancellation watcher on `runtime` propagating `token` into
    /// `flag`.
    fn new(token: CancellationToken, runtime: &tokio::runtime::Handle) -> Self {
        let flag = Arc::new(AtomicBool::new(token.is_cancelled()));
        let flag_writer = Arc::clone(&flag);
        let watcher = runtime.spawn(async move {
            token.cancelled().await;
            flag_writer.store(true, Ordering::Release);
        });
        Self { flag, watcher }
    }

    /// Spawns a cancellation watcher on `runtime` forwarding `token` into an
    /// existing `flag`.
    fn attach(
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
        Self { flag, watcher }
    }
}

impl Drop for CancelBridge {
    fn drop(&mut self) {
        self.watcher.abort();
    }
}

/// Spawns one background [`StreamingSealer`] worker for `(partition, ordinal)`.
///
/// Each [`ReservedBatch`] sent over the sealer channel retains its
/// [`MemoryPool`] reservation until the sealer thread finishes encoding it and
/// drops it.
///
/// # Errors
///
/// Returns [`BulkIngestError`] if spawning the sealer thread or opening the
/// underlying Vortex writer / multipart sink fails.
fn spawn_streaming_sealer(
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

/// RAII cancellation-and-join guard for parallel key-range merge worker threads.
///
/// Guarantees that on any error, panic, or early return, every spawned sibling
/// merge worker is signalled via `cancel` (and `parent_cancel`) and joined to
/// completion before `finish()` returns or the caller runs uncommitted object
/// cleanup.
struct MergeWorkerGuard {
    /// Shared cancellation flag polled inside merge loops and emit callbacks.
    cancel: Arc<AtomicBool>,
    /// Parent request cancellation token also cancelled on abnormal teardown.
    parent_cancel: CancellationToken,
    /// Optional async-to-atomic bridge propagating external cancellation while
    /// `join_oldest` is blocked.
    _cancel_bridge: Option<CancelBridge>,
    /// In-flight parallel merge worker handles not yet harvested.
    handles: Vec<std::thread::JoinHandle<MergeSealerOutcome>>,
}

impl MergeWorkerGuard {
    /// Creates an empty [`MergeWorkerGuard`] bound to `parent_cancel`.
    #[cfg(test)]
    fn new(parent_cancel: CancellationToken) -> Self {
        Self {
            cancel: Arc::new(AtomicBool::new(parent_cancel.is_cancelled())),
            parent_cancel,
            _cancel_bridge: None,
            handles: Vec::new(),
        }
    }

    /// Creates an empty [`MergeWorkerGuard`] bound to `parent_cancel` with an
    /// active runtime bridge so external cancellation flips `cancel` promptly.
    fn with_runtime(parent_cancel: CancellationToken, runtime: &tokio::runtime::Handle) -> Self {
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
    fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    /// Registers one spawned parallel merge worker handle under this guard.
    fn push(&mut self, handle: std::thread::JoinHandle<MergeSealerOutcome>) {
        self.handles.push(handle);
    }

    /// Returns the number of currently unharvested worker handles.
    fn len(&self) -> usize {
        self.handles.len()
    }

    /// Joins the oldest in-flight worker handle and returns its outcome.
    ///
    /// If the worker returns an error or panics, immediately sets the shared
    /// cancellation flag and joins every remaining sibling worker before
    /// returning the error.
    ///
    /// # Errors
    ///
    /// Propagates the worker's [`BulkIngestError`] or returns
    /// [`BulkIngestError::Internal`] if the worker thread panicked.
    fn join_oldest(&mut self) -> MergeSealerOutcome {
        let handle = self.handles.remove(0);
        match handle.join() {
            Ok(Ok(outcome)) => Ok(outcome),
            Ok(Err(error)) => {
                self.cancel_and_join_all();
                Err(error)
            }
            Err(_) => {
                self.cancel_and_join_all();
                Err(BulkIngestError::Internal {
                    detail: "parallel merge sealer thread panicked".to_owned(),
                })
            }
        }
    }

    /// Signals cancellation and joins every remaining worker thread.
    fn cancel_and_join_all(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.parent_cancel.cancel();
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for MergeWorkerGuard {
    fn drop(&mut self) {
        if !self.handles.is_empty() {
            self.cancel_and_join_all();
        }
    }
}

/// Inputs for spawning one parallel key-range merge sealer worker thread.
struct ParallelMergeWorkerArgs {
    /// Shared bulk writer parameters.
    params: Arc<BulkWriterParams>,
    /// Target physical partition.
    partition: PhysicalPartition,
    /// Sequential output file ordinal within `partition`.
    ordinal: u32,
    /// Stamped Arrow schema of the partition.
    schema: arrow::datatypes::SchemaRef,
    /// Thread-local sort specification.
    spec: SortKeySpec,
    /// Spilled sorted runs to merge.
    runs: Vec<Arc<SpilledBlockRun>>,
    /// Strictly disjoint key-range shard assigned to this worker.
    shard: KeyRangeShard,
    /// Shared cancellation flag owned by [`MergeWorkerGuard`].
    worker_cancel: Arc<AtomicBool>,
    /// Whether this sealer drives per-column encoding on the `effective_cpu`-sized
    /// shared work-stealing Vortex encode pool (`true`) or an isolated
    /// per-sealer `CurrentThreadRuntime` (`false`).
    parallel_encode: bool,
}

/// RAII guard ensuring the inner `merge_key_range` producer thread is always
/// unblocked (by dropping `batch_rx` first) and joined to completion before
/// the owning parallel merge sealer thread exits on any normal, error, cancel,
/// or panic path.
struct MergeProducerGuard {
    /// Shared worker cancellation flag signalled on abnormal teardown.
    worker_cancel: Arc<AtomicBool>,
    /// Receiver end of the bounded merge-to-Vortex channel; dropped BEFORE
    /// joining `handle` so a blocked `sync_channel::send` wakes immediately.
    batch_rx: Option<std::sync::mpsc::Receiver<ReservedBatch>>,
    /// Join handle for the inner `merge_key_range` producer thread.
    handle: Option<std::thread::JoinHandle<Result<u64, BulkIngestError>>>,
}

impl MergeProducerGuard {
    /// Drops `batch_rx` (unblocking any blocked producer send) and joins the
    /// inner producer thread, returning its measured `merge_ms` or error.
    ///
    /// # Errors
    ///
    /// Propagates the producer's [`BulkIngestError`] or returns
    /// [`BulkIngestError::Internal`] if the producer thread panicked.
    fn finish(mut self) -> Result<u64, BulkIngestError> {
        drop(self.batch_rx.take());
        let Some(handle) = self.handle.take() else {
            return Ok(0);
        };
        handle.join().map_err(|_| BulkIngestError::Internal {
            detail: "parallel merge producer thread panicked".to_owned(),
        })?
    }
}

impl Drop for MergeProducerGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.worker_cancel.store(true, Ordering::Release);
            drop(self.batch_rx.take());
            let _ = handle.join();
        }
    }
}

/// Spawns one parallel key-range k-way merge + Vortex sealer worker for one
/// disjoint [`KeyRangeShard`].
///
/// Decouples `merge_key_range` from `BifrostVortexWriter::write` via a bounded
/// channel (depth [`MERGE_TO_VORTEX_CHANNEL_CAPACITY`]) carrying
/// [`ReservedBatch`] so IPC decompression/merging overlaps with Vortex encoding
/// while keeping pool charges live and teardown 100% deterministic.
///
/// # Errors
///
/// Returns [`BulkIngestError::Internal`] if the OS thread cannot be spawned.
fn spawn_parallel_merge_sealer(
    args: ParallelMergeWorkerArgs,
) -> Result<std::thread::JoinHandle<MergeSealerOutcome>, BulkIngestError> {
    let ParallelMergeWorkerArgs {
        params,
        partition,
        ordinal,
        schema,
        spec,
        runs,
        shard,
        worker_cancel,
        parallel_encode,
    } = args;
    std::thread::Builder::new()
        .name(format!("bifrost-merge-sealer-{ordinal}"))
        .spawn(move || {
            let mut abnormal_guard = WorkerCancelOnAbnormalExit {
                parent_cancel: params.cancel.clone(),
                worker_cancel: Some(Arc::clone(&worker_cancel)),
                completed_ok: false,
            };

            let (batch_tx, batch_rx) =
                std::sync::mpsc::sync_channel::<ReservedBatch>(MERGE_TO_VORTEX_CHANNEL_CAPACITY);
            let prod_params_cancel = params.cancel.clone();
            let prod_worker_cancel = Arc::clone(&worker_cancel);
            let prod_pool = Arc::clone(&params.memory_pool);
            let prod_schema = Arc::clone(&schema);
            let producer_handle = std::thread::Builder::new()
                .name(format!("bifrost-merge-prod-{ordinal}"))
                .spawn(move || {
                    let mut prod_abnormal = WorkerCancelOnAbnormalExit {
                        parent_cancel: prod_params_cancel.clone(),
                        worker_cancel: Some(Arc::clone(&prod_worker_cancel)),
                        completed_ok: false,
                    };
                    let merge_start = Instant::now();
                    merge_key_range(
                        &runs,
                        &shard,
                        &spec,
                        &prod_schema,
                        &prod_pool,
                        &prod_worker_cancel,
                        |reserved| {
                            if prod_worker_cancel.load(Ordering::Acquire)
                                || prod_params_cancel.is_cancelled()
                            {
                                prod_worker_cancel.store(true, Ordering::Release);
                                return Err(BulkIngestError::ShuttingDown);
                            }
                            if reserved.batch.num_rows() == 0 {
                                return Ok(());
                            }
                            batch_tx
                                .send(reserved)
                                .map_err(|_| BulkIngestError::ShuttingDown)
                        },
                    )?;
                    let merge_ms =
                        u64::try_from(merge_start.elapsed().as_millis()).unwrap_or(u64::MAX);
                    prod_abnormal.completed_ok = true;
                    Ok(merge_ms)
                })
                .map_err(|error| BulkIngestError::Internal {
                    detail: format!("spawn parallel merge producer thread: {error}"),
                })?;

            let producer = MergeProducerGuard {
                worker_cancel: Arc::clone(&worker_cancel),
                batch_rx: Some(batch_rx),
                handle: Some(producer_handle),
            };

            let mut open_writer: Option<OpenPartitionWriter> = None;
            let mut vortex_write_dur = Duration::ZERO;
            let mut consumer_error: Option<BulkIngestError> = None;

            if let Some(rx) = producer.batch_rx.as_ref() {
                while let Ok(reserved) = rx.recv() {
                    if worker_cancel.load(Ordering::Acquire) || params.cancel.is_cancelled() {
                        worker_cancel.store(true, Ordering::Release);
                        consumer_error = Some(BulkIngestError::ShuttingDown);
                        break;
                    }
                    let entry = match open_writer.as_mut() {
                        Some(existing) => existing,
                        None => match open_partition_writer(
                            &params,
                            &partition,
                            ordinal,
                            Arc::clone(&schema),
                            parallel_encode,
                        ) {
                            Ok(opened) => open_writer.insert(opened),
                            Err(error) => {
                                consumer_error = Some(error);
                                break;
                            }
                        },
                    };
                    let batch_rows = u64::try_from(reserved.batch.num_rows()).unwrap_or(u64::MAX);
                    let write_start = Instant::now();
                    if let Err(error) = entry.writer.write(&reserved.batch) {
                        consumer_error = Some(BulkIngestError::Internal {
                            detail: format!(
                                "Vortex encode failed for {}: {error}",
                                params.table_fqn
                            ),
                        });
                        break;
                    }
                    vortex_write_dur += write_start.elapsed();
                    drop(reserved);
                    entry.rows = entry.rows.saturating_add(batch_rows);
                }
            }

            if let Some(err) = consumer_error {
                worker_cancel.store(true, Ordering::Release);
                // Drops `batch_rx` before joining producer so any blocked
                // `batch_tx.send` wakes immediately.
                drop(producer);
                drop(open_writer);
                return Err(err);
            }

            let merge_ms = producer.finish()?;

            let Some(writer) = open_writer else {
                abnormal_guard.completed_ok = true;
                return Ok(None);
            };
            if worker_cancel.load(Ordering::Acquire) || params.cancel.is_cancelled() {
                return Err(BulkIngestError::ShuttingDown);
            }
            let seal_start = Instant::now();
            let (data_file, file_size) = seal_partition_writer(&params, &partition, writer)?;
            let vortex_seal_ms =
                u64::try_from(seal_start.elapsed().as_millis()).unwrap_or(u64::MAX);
            let vortex_write_ms = u64::try_from(vortex_write_dur.as_millis()).unwrap_or(u64::MAX);
            tracing::info!(
                table = %params.table_fqn,
                bulk_op_id = %params.bulk_op_id,
                ordinal,
                rows = data_file.record_count(),
                bytes = file_size,
                merge_ms,
                vortex_write_ms,
                vortex_seal_ms,
                "bulk load merge shard sealed"
            );
            abnormal_guard.completed_ok = true;
            Ok(Some((partition, ordinal, data_file, file_size)))
        })
        .map_err(|error| BulkIngestError::Internal {
            detail: format!("spawn parallel merge sealer thread: {error}"),
        })
}

/// Number of tiny monotonic wraparound retirements after which a sorted
/// partition falls back to the bounded external-sort buffer to avoid
/// tiny-file explosion on batch-level reverse-sorted or shuffled streams.
const TINY_WRAPAROUND_FALLBACK_THRESHOLD: usize = 8;

/// Number of `BatchOrder::Unsorted` batches after which a sorted partition
/// routes remaining batches directly to the bounded external-sort buffer
/// without per-batch monotonicity inspection.
const UNSORTED_FALLBACK_THRESHOLD: usize = 2;

/// Returns the additional byte overhead required when `array` is stored in
/// Bifrost's Vortex storage schema, where `FixedSizeBinary` at any nesting
/// depth is widened to `Binary` and gains an `i32` offsets buffer of
/// `(len + 1) * size_of::<i32>()` bytes.
#[must_use]
fn storage_expansion_overhead_bytes(array: &dyn arrow::array::Array) -> usize {
    use arrow::array::{FixedSizeListArray, LargeListArray, ListArray, MapArray, StructArray};
    use arrow::datatypes::DataType;

    match array.data_type() {
        DataType::FixedSizeBinary(_) => array
            .len()
            .saturating_add(1)
            .saturating_mul(std::mem::size_of::<i32>()),
        DataType::Struct(_) => array.as_any().downcast_ref::<StructArray>().map_or(0, |s| {
            s.columns().iter().fold(0_usize, |acc, col| {
                acc.saturating_add(storage_expansion_overhead_bytes(col.as_ref()))
            })
        }),
        DataType::List(_) => array
            .as_any()
            .downcast_ref::<ListArray>()
            .map_or(0, |list| {
                storage_expansion_overhead_bytes(list.values().as_ref())
            }),
        DataType::LargeList(_) => array
            .as_any()
            .downcast_ref::<LargeListArray>()
            .map_or(0, |list| {
                storage_expansion_overhead_bytes(list.values().as_ref())
            }),
        DataType::FixedSizeList(_, _) => array
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .map_or(0, |list| {
                storage_expansion_overhead_bytes(list.values().as_ref())
            }),
        DataType::Map(_, _) => array
            .as_any()
            .downcast_ref::<MapArray>()
            .map_or(0, |map| storage_expansion_overhead_bytes(map.entries())),
        _ => 0,
    }
}

/// Returns the decoded Arrow byte upper bound for `batch`, covering both its
/// logical Arrow buffers and any nested Vortex storage-schema expansion
/// overhead (`FixedSizeBinary` -> `Binary` offsets at any nesting depth).
#[must_use]
fn batch_storage_decoded_bytes(batch: &RecordBatch) -> usize {
    let logical = batch_buffer_bytes(batch)
        .max(batch.get_array_memory_size())
        .max(1);
    let expansion = batch.columns().iter().fold(0_usize, |acc, col| {
        acc.saturating_add(storage_expansion_overhead_bytes(col.as_ref()))
    });
    logical.saturating_add(expansion)
}

/// Sliding-window upper-bound tracker for the maximum decoded Arrow byte size
/// of any contiguous `SPILL_BLOCK_ROWS`-row chunk read back from a provisional
/// Vortex file during overlap repair, including both logical Arrow buffers and
/// any nested Vortex storage-schema expansion overhead.
///
/// Tracks consecutive streamed batches whose interior row count stays strictly
/// below [`SPILL_BLOCK_ROWS`]; every `SPILL_BLOCK_ROWS`-row scan chunk can
/// intersect at most the batches currently in the window, so `max_bytes` is a
/// sound decoded upper bound regardless of Vortex compression ratio,
/// variable-length column skew, or nested storage-schema expansion.
#[derive(Default)]
struct ChunkDecodedBoundTracker {
    /// Active sliding window of `(row_count, decoded_bytes)` entries.
    window: VecDeque<(usize, usize)>,
    /// Total rows currently in `window`.
    window_rows: usize,
    /// Total decoded bytes currently in `window`.
    window_bytes: usize,
    /// Maximum `window_bytes` observed across all streamed batches.
    max_bytes: usize,
}

impl ChunkDecodedBoundTracker {
    /// Observes one non-empty streamed [`RecordBatch`], recording its row
    /// count and storage-expanded decoded byte upper bound.
    fn observe(&mut self, batch: &RecordBatch) {
        self.record(batch.num_rows(), batch_storage_decoded_bytes(batch));
    }

    /// Records one non-empty streamed batch of `rows` rows and `decoded_bytes`
    /// storage-expanded decoded Arrow bytes.
    fn record(&mut self, rows: usize, decoded_bytes: usize) {
        let bytes = decoded_bytes.max(1);
        self.window.push_back((rows, bytes));
        self.window_rows = self.window_rows.saturating_add(rows);
        self.window_bytes = self.window_bytes.saturating_add(bytes);
        while self.window.len() >= 3 {
            let front_rows = self.window.front().map_or(0, |&(r, _)| r);
            let back_rows = self.window.back().map_or(0, |&(r, _)| r);
            let interior_rows = self
                .window_rows
                .saturating_sub(front_rows)
                .saturating_sub(back_rows);
            if interior_rows < SPILL_BLOCK_ROWS {
                break;
            }
            if let Some((evicted_rows, evicted_bytes)) = self.window.pop_front() {
                self.window_rows = self.window_rows.saturating_sub(evicted_rows);
                self.window_bytes = self.window_bytes.saturating_sub(evicted_bytes);
            }
        }
        self.max_bytes = self.max_bytes.max(self.window_bytes);
    }

    /// Returns the recorded decoded byte upper bound for any
    /// `SPILL_BLOCK_ROWS`-row chunk in this provisional file.
    const fn max_bytes(&self) -> usize {
        self.max_bytes
    }
}

/// Completed provisional Vortex file staged in object storage with its
/// verified `[min_key, max_key]` key bounds.
struct StagedVortexFile {
    /// Physical partition owning this staged file.
    partition: PhysicalPartition,
    /// Sequential file ordinal assigned when the provisional sealer opened.
    ordinal: u32,
    /// Warehouse-relative object key for targeted deletion if overlap repair
    /// replaces this provisional file.
    object_key: String,
    /// Sealed Iceberg `DataFile` descriptor.
    data_file: DataFile,
    /// Encoded Vortex file size in bytes.
    file_size: u64,
    /// Minimum sort key in this file, retaining its memory reservation.
    min_key: ReservedKey,
    /// Maximum sort key in this file, retaining its memory reservation.
    max_key: ReservedKey,
    /// Exact upper bound on decoded Arrow bytes (including nested Vortex
    /// storage-schema expansion overhead) for any `SPILL_BLOCK_ROWS`-row chunk
    /// read back from this file during overlap repair.
    max_chunk_decoded_bytes: usize,
}

/// In-flight background provisional Vortex sealer handle paired with its
/// verified `[min_key, max_key]` key bounds.
struct StagedSealerHandle {
    /// Join handle for the background [`StreamingSealer`] thread.
    handle: std::thread::JoinHandle<SealerOutcome>,
    /// Minimum sort key of all rows sent to this sealer.
    min_key: ReservedKey,
    /// Maximum sort key of all rows sent to this sealer.
    max_key: ReservedKey,
    /// Exact upper bound on decoded Arrow bytes (including nested Vortex
    /// storage-schema expansion overhead) for any `SPILL_BLOCK_ROWS`-row chunk
    /// read back from this file during overlap repair.
    max_chunk_decoded_bytes: usize,
}

/// Active monotonic streaming Vortex sealer for one sorted partition.
struct ActiveSortedSealer {
    /// Background streaming Vortex sealer handle and batch channel.
    sealer: StreamingSealer,
    /// Minimum (first) sort key sent to this sealer, retaining its pool charge.
    min_key: ReservedKey,
    /// Maximum (latest) sort key sent to this sealer, retaining its pool charge.
    max_key: ReservedKey,
    /// Pending equal-key rollover boundary set once `estimated_bytes >= roll_target_bytes`;
    /// retirement waits until the first row strictly greater than this key.
    pending_roll_boundary: Option<ReservedKey>,
    /// Total rows sent to this sealer so far.
    rows: u64,
    /// Total uncompressed bytes sent to this sealer so far.
    uncompressed_bytes: u64,
    /// Sliding-window upper bound on decoded `SPILL_BLOCK_ROWS`-row chunks.
    chunk_decoded_bound: ChunkDecodedBoundTracker,
}

/// Per-partition streaming-Vortex and fallback external-sort coordinator for
/// tables declaring non-trivial `sort_keys`.
struct SortedPartitionState {
    /// Compiled sort specification for boundary verification and overlap repair.
    spec: SortKeySpec,
    /// Stamped Arrow schema of this partition.
    schema: arrow::datatypes::SchemaRef,
    /// Active monotonic streaming Vortex sealer (`None` when idle or retired).
    active_sealer: Option<ActiveSortedSealer>,
    /// Completed provisional Vortex files staged for this partition.
    staged_files: Vec<StagedVortexFile>,
    /// Lazy fallback bounded external-sort buffer used when genuinely unsorted
    /// batches or excessive tiny wraparounds arrive.
    sort_buffer: Option<PartitionSortBuffer>,
    /// Count of tiny monotonic runs retired due to cross-batch wraparounds.
    tiny_wraparound_count: usize,
    /// Count of `BatchOrder::Unsorted` batches observed on this partition.
    unsorted_batch_count: usize,
    /// Set to `true` once disorder heuristics confirm the stream is genuinely
    /// unsorted and should route directly into `sort_buffer`.
    force_sort_buffer: bool,
}

/// One sorted piece participating in interval-local overlap repair at
/// [`BulkWriterState::finish`].
enum SortedPiece {
    /// Provisional Vortex file already uploaded to object storage.
    Vortex(Box<StagedVortexFile>),
    /// Spilled `8,192`-row block-indexed Arrow IPC run on local scratch disk.
    Spill(Arc<SpilledBlockRun>),
}

impl SortedPiece {
    /// Returns the minimum sort key of this piece.
    fn min_key(&self) -> &ReservedKey {
        match self {
            Self::Vortex(v) => &v.min_key,
            Self::Spill(run) => run.min_key(),
        }
    }

    /// Returns the maximum sort key of this piece.
    fn max_key(&self) -> &ReservedKey {
        match self {
            Self::Vortex(v) => &v.max_key,
            Self::Spill(run) => run.max_key(),
        }
    }
}

/// Stateful bulk-load write pipeline executing on a blocking thread.
///
/// Owns schema conformance state, active per-partition streaming Vortex
/// sealers, bounded background sealing handles, sorted-partition streaming and
/// overlap-repair state, and accumulated output statistics.
struct BulkWriterState {
    /// Immutable parameters shared across concurrent Vortex sealer threads.
    params: Arc<BulkWriterParams>,
    /// Maximum concurrent background Vortex file sealers.
    sealer_limit: usize,
    /// Cached schema conformance plan keyed by incoming batch schema.
    conform_plan: Option<(arrow::datatypes::SchemaRef, ConformPlan)>,
    /// Active per-partition background streaming Vortex sealers (used for
    /// unsorted tables and finish-time direct/overlap-repair output writing).
    open_sealers: BTreeMap<PhysicalPartition, StreamingSealer>,
    /// Rolled files currently finishing Vortex encoding/sealing in the background.
    sealing_handles: Vec<std::thread::JoinHandle<SealerOutcome>>,
    /// Per-partition streaming-Vortex and fallback sort state when the table
    /// declares non-trivial `sort_keys`.
    sorted_partitions: BTreeMap<PhysicalPartition, SortedPartitionState>,
    /// Retired provisional sorted Vortex sealers currently finishing in the
    /// background, paired with their verified `[min_key, max_key]` bounds.
    staged_sealing_handles: Vec<StagedSealerHandle>,
    /// Async-to-atomic cancellation bridge shared with per-partition
    /// background spill workers and finish-time reduction loops.
    cancel_bridge: CancelBridge,
    /// Next sequential file ordinal per physical partition.
    next_ordinals: BTreeMap<PhysicalPartition, u32>,
    /// Completed Iceberg `DataFile` entries keyed by `(partition, ordinal)`
    /// for deterministic commit ordering.
    completed_files: Vec<(PhysicalPartition, u32, DataFile)>,
    /// Total rows written across all partitions and files.
    total_rows: u64,
    /// Total encoded bytes written across all sealed files.
    total_bytes: u64,
}

impl BulkWriterState {
    /// Initializes an empty writer state for `params`.
    fn new(params: BulkWriterParams) -> Self {
        let cancel_bridge = CancelBridge::new(params.cancel.clone(), &params.runtime);
        let sealer_limit = max_concurrent_sealers(params.effective_cpu);
        Self {
            params: Arc::new(params),
            sealer_limit,
            conform_plan: None,
            open_sealers: BTreeMap::new(),
            sealing_handles: Vec::new(),
            sorted_partitions: BTreeMap::new(),
            staged_sealing_handles: Vec::new(),
            cancel_bridge,
            next_ordinals: BTreeMap::new(),
            completed_files: Vec::new(),
            total_rows: 0,
            total_bytes: 0,
        }
    }

    /// Joins completed background sealers until active background sealers are
    /// below `target_max`.
    fn drain_sealing_handles(&mut self, target_max: usize) -> Result<(), BulkIngestError> {
        while self.sealing_handles.len() > target_max {
            let handle = self.sealing_handles.remove(0);
            let outcome = handle.join().map_err(|_| BulkIngestError::Internal {
                detail: "bulk Vortex sealer thread panicked".to_owned(),
            })??;
            let (partition, ordinal, data_file, file_size) = outcome;
            self.total_bytes = self.total_bytes.saturating_add(file_size);
            self.completed_files.push((partition, ordinal, data_file));
        }
        Ok(())
    }

    /// Closes an active streaming sealer for `partition` and moves its handle
    /// into `sealing_handles` for background completion.
    fn retire_streaming_sealer(
        &mut self,
        partition: &PhysicalPartition,
    ) -> Result<(), BulkIngestError> {
        if let Some(sealer) = self.open_sealers.remove(partition) {
            let StreamingSealer { tx, handle, .. } = sealer;
            // Dropping `tx` signals EOF to the background sealer thread.
            drop(tx);
            let next_ord = self.next_ordinals.entry(partition.clone()).or_insert(0);
            *next_ord = next_ord.saturating_add(1);
            self.sealing_handles.push(handle);
            self.drain_sealing_handles(self.sealer_limit)?;
        }
        Ok(())
    }

    /// Sends one memory-reserved `slice` to `partition`'s active background
    /// Vortex sealer (spawning one if none is open) and returns `true` when
    /// `sealer.estimated_bytes >= roll_target_bytes`.
    ///
    /// Does **not** retire the sealer so sorted callers can defer rolling until
    /// the next strict key change.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError`] on cancellation, partition cap overflow, or
    /// sealer thread failure.
    fn send_to_partition_sealer(
        &mut self,
        partition: &PhysicalPartition,
        slice: ReservedBatch,
    ) -> Result<bool, BulkIngestError> {
        if slice.batch.num_rows() == 0 {
            return Ok(false);
        }
        if self.params.cancel.is_cancelled() {
            return Err(BulkIngestError::ShuttingDown);
        }
        if !self.open_sealers.contains_key(partition) {
            if self.open_sealers.len() >= self.params.max_open_partitions {
                return Err(BulkIngestError::CapacityExceeded {
                    detail: format!(
                        "bulk load exceeded maximum open partition writers ({})",
                        self.params.max_open_partitions
                    ),
                });
            }
            let ordinal = *self.next_ordinals.entry(partition.clone()).or_insert(0);
            let sealer = loop {
                match spawn_streaming_sealer(
                    Arc::clone(&self.params),
                    partition.clone(),
                    ordinal,
                    slice.batch.schema(),
                ) {
                    Ok(sealer) => break sealer,
                    Err(BulkIngestError::CapacityExceeded { .. })
                        if !self.sealing_handles.is_empty() =>
                    {
                        let target = self.sealing_handles.len().saturating_sub(1);
                        self.drain_sealing_handles(target)?;
                    }
                    Err(error) => return Err(error),
                }
            };
            self.open_sealers.insert(partition.clone(), sealer);
        }

        let slice_rows = u64::try_from(slice.batch.num_rows()).unwrap_or(u64::MAX);
        let slice_bytes = u64::try_from(slice.batch.get_array_memory_size()).unwrap_or(u64::MAX);
        let send_failed_or_roll = {
            let sealer = self
                .open_sealers
                .get(partition)
                .expect("partition sealer was just inserted or existed");
            sealer.queued_bytes.fetch_add(slice_bytes, Ordering::AcqRel);
            if sealer.tx.send(slice).is_err() {
                sealer.queued_bytes.fetch_sub(slice_bytes, Ordering::AcqRel);
                None
            } else {
                let est = sealer.estimated_bytes.load(Ordering::Acquire);
                let effective = if est > 0 {
                    est
                } else {
                    sealer.queued_bytes.load(Ordering::Acquire)
                };
                Some(effective >= self.params.roll_target_bytes)
            }
        };
        let Some(should_roll) = send_failed_or_roll else {
            if let Some(failed) = self.open_sealers.remove(partition) {
                let _ = failed
                    .handle
                    .join()
                    .map_err(|_| BulkIngestError::Internal {
                        detail: "bulk Vortex sealer thread panicked".to_owned(),
                    })??;
            }
            return Err(BulkIngestError::Internal {
                detail: format!(
                    "bulk Vortex sealer closed unexpectedly for {}",
                    self.params.table_fqn
                ),
            });
        };

        self.total_rows = self.total_rows.saturating_add(slice_rows);
        Ok(should_roll)
    }

    /// Writes one unsorted-table `slice` into `partition`'s active background
    /// Vortex sealer, rolling to a new concurrent sealer whenever
    /// `estimated_size() >= roll_target_bytes`.
    fn write_partition_slice(
        &mut self,
        partition: &PhysicalPartition,
        slice: ReservedBatch,
    ) -> Result<(), BulkIngestError> {
        if self.send_to_partition_sealer(partition, slice)? {
            self.retire_streaming_sealer(partition)?;
        }
        Ok(())
    }

    /// Joins completed background provisional sorted Vortex sealers until at
    /// most `target_max` remain in flight, recording each completed file in its
    /// owning partition's `staged_files` list.
    ///
    /// # Errors
    ///
    /// Propagates any background sealer error or returns
    /// [`BulkIngestError::Internal`] if a sealer thread panicked.
    fn drain_staged_sealing_handles(&mut self, target_max: usize) -> Result<(), BulkIngestError> {
        while self.staged_sealing_handles.len() > target_max {
            let staged_handle = self.staged_sealing_handles.remove(0);
            let outcome =
                staged_handle
                    .handle
                    .join()
                    .map_err(|_| BulkIngestError::Internal {
                        detail: "bulk sorted Vortex sealer thread panicked".to_owned(),
                    })??;
            let (partition, ordinal, data_file, file_size) = outcome;
            let object_key = relativize_uri(&self.params.warehouse_prefix, data_file.file_path())?;
            if let Some(state) = self.sorted_partitions.get_mut(&partition) {
                state.staged_files.push(StagedVortexFile {
                    partition,
                    ordinal,
                    object_key,
                    data_file,
                    file_size,
                    min_key: staged_handle.min_key,
                    max_key: staged_handle.max_key,
                    max_chunk_decoded_bytes: staged_handle.max_chunk_decoded_bytes,
                });
            }
        }
        Ok(())
    }

    /// Retires the active monotonic sorted Vortex sealer for `partition` (if
    /// open), moving its handle and verified `[min_key, max_key]` bounds into
    /// `self.staged_sealing_handles` for background completion.
    ///
    /// # Errors
    ///
    /// Propagates any error from draining excess background sealer handles.
    fn retire_sorted_sealer(
        &mut self,
        partition: &PhysicalPartition,
    ) -> Result<(), BulkIngestError> {
        let active = self
            .sorted_partitions
            .get_mut(partition)
            .and_then(|state| state.active_sealer.take());
        if let Some(active) = active {
            let ActiveSortedSealer {
                sealer: StreamingSealer { tx, handle, .. },
                min_key,
                max_key,
                chunk_decoded_bound,
                ..
            } = active;
            drop(tx);
            self.staged_sealing_handles.push(StagedSealerHandle {
                handle,
                min_key,
                max_key,
                max_chunk_decoded_bytes: chunk_decoded_bound.max_bytes(),
            });
            self.drain_staged_sealing_handles(self.sealer_limit)?;
        }
        Ok(())
    }

    /// Opens a fresh monotonic [`ActiveSortedSealer`] for `partition`, sends
    /// `slice` to it, and records `min_key`, `max_key`, and any immediate
    /// `pending_roll_boundary`.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError`] on cancellation, memory-pool refusal, or
    /// sealer thread failure.
    fn open_sorted_sealer_with_batch(
        &mut self,
        partition: &PhysicalPartition,
        slice: ReservedBatch,
        min_key: ReservedKey,
        max_key: ReservedKey,
    ) -> Result<(), BulkIngestError> {
        if self.params.cancel.is_cancelled() {
            return Err(BulkIngestError::ShuttingDown);
        }
        let ordinal = {
            let next_ord = self.next_ordinals.entry(partition.clone()).or_insert(0);
            let ord = *next_ord;
            *next_ord = next_ord.saturating_add(1);
            ord
        };
        let sealer = loop {
            match spawn_streaming_sealer(
                Arc::clone(&self.params),
                partition.clone(),
                ordinal,
                slice.batch.schema(),
            ) {
                Ok(sealer) => break sealer,
                Err(BulkIngestError::CapacityExceeded { .. })
                    if !self.staged_sealing_handles.is_empty() =>
                {
                    let target = self.staged_sealing_handles.len().saturating_sub(1);
                    self.drain_staged_sealing_handles(target)?;
                }
                Err(error) => return Err(error),
            }
        };
        // Register the spawned worker in `state.active_sealer` immediately so
        // any subsequent fallible step (channel send or rollover-key clone)
        // cannot detach the background sealer thread from drop-time settlement.
        let slice_rows = u64::try_from(slice.batch.num_rows()).unwrap_or(u64::MAX);
        let slice_bytes = u64::try_from(slice.batch.get_array_memory_size()).unwrap_or(u64::MAX);
        {
            let state = self
                .sorted_partitions
                .get_mut(partition)
                .expect("sorted partition state exists");
            state.active_sealer = Some(ActiveSortedSealer {
                sealer,
                min_key,
                max_key,
                pending_roll_boundary: None,
                rows: 0,
                uncompressed_bytes: 0,
                chunk_decoded_bound: ChunkDecodedBoundTracker::default(),
            });
        }

        let send_outcome = {
            let state = self
                .sorted_partitions
                .get_mut(partition)
                .expect("sorted partition state exists");
            let active = state
                .active_sealer
                .as_mut()
                .expect("active sorted sealer was just inserted");
            active
                .sealer
                .queued_bytes
                .fetch_add(slice_bytes, Ordering::AcqRel);
            active.chunk_decoded_bound.observe(&slice.batch);
            if active.sealer.tx.send(slice).is_err() {
                active
                    .sealer
                    .queued_bytes
                    .fetch_sub(slice_bytes, Ordering::AcqRel);
                None
            } else {
                active.rows = slice_rows;
                active.uncompressed_bytes = slice_bytes;
                let est = active.sealer.estimated_bytes.load(Ordering::Acquire);
                let effective = if est > 0 {
                    est
                } else {
                    active.sealer.queued_bytes.load(Ordering::Acquire)
                };
                Some(effective >= self.params.roll_target_bytes)
            }
        };
        let Some(should_roll) = send_outcome else {
            if let Some(failed) = self
                .sorted_partitions
                .get_mut(partition)
                .and_then(|state| state.active_sealer.take())
            {
                let _ = failed
                    .sealer
                    .handle
                    .join()
                    .map_err(|_| BulkIngestError::Internal {
                        detail: "bulk sorted Vortex sealer thread panicked".to_owned(),
                    })??;
            }
            return Err(BulkIngestError::Internal {
                detail: format!(
                    "bulk sorted Vortex sealer closed unexpectedly for {}",
                    self.params.table_fqn
                ),
            });
        };
        if should_roll {
            let boundary = self
                .sorted_partitions
                .get(partition)
                .and_then(|state| state.active_sealer.as_ref())
                .expect("active sorted sealer exists")
                .max_key
                .try_clone(&self.params.memory_pool, "bifrost-bulk-rollover-keys")?;
            let state = self
                .sorted_partitions
                .get_mut(partition)
                .expect("sorted partition state exists");
            state
                .active_sealer
                .as_mut()
                .expect("active sorted sealer exists")
                .pending_roll_boundary = Some(boundary);
        }
        Ok(())
    }

    /// Sends one monotonic `slice` (whose first key is `>= active.max_key`) to
    /// `partition`'s currently open [`ActiveSortedSealer`], updating `max_key`
    /// and returning `true` when `estimated_bytes >= roll_target_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError`] on cancellation or sealer thread failure.
    fn send_to_active_sorted_sealer(
        &mut self,
        partition: &PhysicalPartition,
        slice: ReservedBatch,
        last_key: ReservedKey,
    ) -> Result<bool, BulkIngestError> {
        if self.params.cancel.is_cancelled() {
            return Err(BulkIngestError::ShuttingDown);
        }
        let slice_rows = u64::try_from(slice.batch.num_rows()).unwrap_or(u64::MAX);
        let slice_bytes = u64::try_from(slice.batch.get_array_memory_size()).unwrap_or(u64::MAX);
        let send_outcome = {
            let state = self
                .sorted_partitions
                .get_mut(partition)
                .expect("sorted partition state exists");
            let active = state
                .active_sealer
                .as_mut()
                .expect("active sorted sealer exists");
            active
                .sealer
                .queued_bytes
                .fetch_add(slice_bytes, Ordering::AcqRel);
            active.chunk_decoded_bound.observe(&slice.batch);
            if active.sealer.tx.send(slice).is_err() {
                active
                    .sealer
                    .queued_bytes
                    .fetch_sub(slice_bytes, Ordering::AcqRel);
                None
            } else {
                active.max_key = last_key;
                active.rows = active.rows.saturating_add(slice_rows);
                active.uncompressed_bytes = active.uncompressed_bytes.saturating_add(slice_bytes);
                let est = active.sealer.estimated_bytes.load(Ordering::Acquire);
                let effective = if est > 0 {
                    est
                } else {
                    active.sealer.queued_bytes.load(Ordering::Acquire)
                };
                Some(effective >= self.params.roll_target_bytes)
            }
        };
        let Some(should_roll) = send_outcome else {
            if let Some(failed) = self
                .sorted_partitions
                .get_mut(partition)
                .and_then(|state| state.active_sealer.take())
            {
                let _ = failed
                    .sealer
                    .handle
                    .join()
                    .map_err(|_| BulkIngestError::Internal {
                        detail: "bulk sorted Vortex sealer thread panicked".to_owned(),
                    })??;
            }
            return Err(BulkIngestError::Internal {
                detail: format!(
                    "bulk sorted Vortex sealer closed unexpectedly for {}",
                    self.params.table_fqn
                ),
            });
        };
        Ok(should_roll)
    }

    /// Pushes `slice` into `partition`'s lazy fallback [`PartitionSortBuffer`],
    /// creating the buffer on first use.
    ///
    /// # Errors
    ///
    /// Propagates any error from [`PartitionSortBuffer::push`] or `SortKeySpec`
    /// cloning.
    fn push_to_fallback_sort_buffer(
        &mut self,
        partition: &PhysicalPartition,
        slice: ReservedBatch,
    ) -> Result<(), BulkIngestError> {
        let state = self
            .sorted_partitions
            .get_mut(partition)
            .expect("sorted partition state exists");
        if state.sort_buffer.is_none() {
            let buffer_spec = state.spec.clone_for_worker()?;
            state.sort_buffer = Some(PartitionSortBuffer::for_memory_pool(
                buffer_spec,
                Arc::clone(&state.schema),
                Arc::clone(&self.params.memory_pool),
                Arc::clone(&self.cancel_bridge.flag),
                self.params.effective_cpu,
            ));
        }
        state
            .sort_buffer
            .as_mut()
            .expect("fallback sort buffer initialized")
            .push(slice)
    }

    /// Streams one verified monotonic `slice` (`[first_key, last_key]`) directly
    /// into `partition`'s active provisional Vortex sealer, rolling cleanly at
    /// equal-key boundaries around `roll_target_bytes` and handling cross-batch
    /// wraparounds without spilling to `/tmp`.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError`] on key inspection, memory-pool refusal,
    /// cancellation, or sealer failure.
    fn stream_monotonic_batch(
        &mut self,
        partition: &PhysicalPartition,
        slice: ReservedBatch,
        first_key: ReservedKey,
        last_key: ReservedKey,
    ) -> Result<(), BulkIngestError> {
        if slice.batch.num_rows() == 0 {
            return Ok(());
        }

        // Check whether this monotonic batch wraps around relative to the
        // currently active provisional sealer's `max_key`.
        let wraparound_info = self
            .sorted_partitions
            .get(partition)
            .and_then(|state| state.active_sealer.as_ref())
            .map(|active| {
                let wraps = first_key < active.max_key;
                let tiny = active.uncompressed_bytes < self.params.roll_target_bytes / 16
                    && active.rows < 65_536;
                (wraps, tiny)
            });

        if let Some((true, tiny)) = wraparound_info {
            self.retire_sorted_sealer(partition)?;
            if tiny {
                let state = self
                    .sorted_partitions
                    .get_mut(partition)
                    .expect("sorted partition state exists");
                state.tiny_wraparound_count = state.tiny_wraparound_count.saturating_add(1);
                if state.tiny_wraparound_count >= TINY_WRAPAROUND_FALLBACK_THRESHOLD {
                    state.force_sort_buffer = true;
                    drop(first_key);
                    drop(last_key);
                    return self.push_to_fallback_sort_buffer(partition, slice);
                }
            }
        }

        let has_active = self
            .sorted_partitions
            .get(partition)
            .is_some_and(|state| state.active_sealer.is_some());
        if !has_active {
            return self.open_sorted_sealer_with_batch(partition, slice, first_key, last_key);
        }

        // Active sealer exists with `first_key >= active.max_key`. Check if a
        // rollover is pending so equal-key runs are never split across files.
        let split_decision = {
            let state = self
                .sorted_partitions
                .get(partition)
                .expect("sorted partition state exists");
            let active = state
                .active_sealer
                .as_ref()
                .expect("active sorted sealer checked above");
            if let Some(boundary) = active.pending_roll_boundary.as_ref() {
                Some(state.spec.first_row_strictly_greater_than(
                    &slice.batch,
                    boundary,
                    &self.params.memory_pool,
                )?)
            } else {
                None
            }
        };

        match split_decision {
            Some(0) => {
                // Every row in `slice` is strictly greater than the pending
                // roll boundary: retire the active file and open a fresh one.
                self.retire_sorted_sealer(partition)?;
                self.open_sorted_sealer_with_batch(partition, slice, first_key, last_key)
            }
            Some(split_idx) if split_idx == slice.batch.num_rows() => {
                // Entire batch continues the equal-key run; stay in current file.
                let _ = self.send_to_active_sorted_sealer(partition, slice, last_key)?;
                Ok(())
            }
            Some(split_idx) => {
                // Equal-key run terminates mid-batch: finish current file with
                // `head` (`0..split_idx`), retire it, and start a fresh file
                // with `tail` (`split_idx..`).
                drop(first_key);
                let (head, tail) = slice.split_at(split_idx);
                let (head_last_key, tail_first_key) = {
                    let state = self
                        .sorted_partitions
                        .get(partition)
                        .expect("sorted partition state exists");
                    let head_last = state
                        .spec
                        .last_key(&head.batch, &self.params.memory_pool)?
                        .expect("non-empty head slice");
                    let (tail_first, _tail_last) = state
                        .spec
                        .first_and_last_key_reserved(
                            &tail.batch,
                            &self.params.memory_pool,
                            "bifrost-bulk-rollover-keys",
                        )?
                        .expect("non-empty tail slice");
                    (head_last, tail_first)
                };
                let _ = self.send_to_active_sorted_sealer(partition, head, head_last_key)?;
                self.retire_sorted_sealer(partition)?;
                self.open_sorted_sealer_with_batch(partition, tail, tail_first_key, last_key)
            }
            None => {
                drop(first_key);
                if self.send_to_active_sorted_sealer(partition, slice, last_key)? {
                    let boundary = {
                        let state = self
                            .sorted_partitions
                            .get(partition)
                            .expect("sorted partition state exists");
                        let active = state
                            .active_sealer
                            .as_ref()
                            .expect("active sorted sealer exists");
                        active
                            .max_key
                            .try_clone(&self.params.memory_pool, "bifrost-bulk-rollover-keys")?
                    };
                    let state = self
                        .sorted_partitions
                        .get_mut(partition)
                        .expect("sorted partition state exists");
                    if let Some(active) = state.active_sealer.as_mut() {
                        active.pending_roll_boundary = Some(boundary);
                    }
                }
                Ok(())
            }
        }
    }

    /// Routes one conformed, memory-reserved `slice` for a sorted `partition`:
    /// verifies full cluster key order in `O(N)` (zero-alloc primitive scan +
    /// boundary `RowConverter`), streams monotonic runs (including
    /// `SingleWraparound` split into head + tail) directly into concurrent
    /// provisional Vortex writers, and routes genuinely unsorted batches into
    /// the lazy bounded external-sort buffer.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError`] on partition cap overflow, memory-pool
    /// refusal, cancellation, or sealer/sort failure.
    fn write_sorted_batch(
        &mut self,
        partition: &PhysicalPartition,
        slice: ReservedBatch,
    ) -> Result<(), BulkIngestError> {
        if slice.batch.num_rows() == 0 {
            return Ok(());
        }
        if !self.sorted_partitions.contains_key(partition) {
            if self.sorted_partitions.len() >= self.params.max_open_partitions {
                return Err(BulkIngestError::CapacityExceeded {
                    detail: format!(
                        "bulk load exceeded maximum open partition writers ({})",
                        self.params.max_open_partitions
                    ),
                });
            }
            let spec = SortKeySpec::try_new(
                &self.params.table_fqn,
                &slice.batch.schema(),
                self.params.definition.layout.sort_keys(),
            )?;
            self.sorted_partitions.insert(
                partition.clone(),
                SortedPartitionState {
                    spec,
                    schema: slice.batch.schema(),
                    active_sealer: None,
                    staged_files: Vec::new(),
                    sort_buffer: None,
                    tiny_wraparound_count: 0,
                    unsorted_batch_count: 0,
                    force_sort_buffer: false,
                },
            );
        }

        if self
            .sorted_partitions
            .get(partition)
            .is_some_and(|state| state.force_sort_buffer)
        {
            return self.push_to_fallback_sort_buffer(partition, slice);
        }

        let order = loop {
            let inspect_result = {
                let state = self
                    .sorted_partitions
                    .get(partition)
                    .expect("sorted partition state exists");
                state
                    .spec
                    .inspect_batch_order_reserved(&slice.batch, &self.params.memory_pool)
            };
            match inspect_result {
                Ok(order) => break order,
                Err(BulkIngestError::CapacityExceeded { .. })
                    if !self.staged_sealing_handles.is_empty() =>
                {
                    let target = self.staged_sealing_handles.len().saturating_sub(1);
                    self.drain_staged_sealing_handles(target)?;
                }
                Err(error) => return Err(error),
            }
        };
        let Some(order) = order else {
            return Ok(());
        };

        match order {
            BatchOrder::Monotonic {
                first_key,
                last_key,
            } => self.stream_monotonic_batch(partition, slice, first_key, last_key),
            BatchOrder::SingleWraparound {
                split_at,
                head_first_key,
                head_last_key,
                tail_first_key,
                tail_last_key,
            } => {
                let (head, tail) = slice.split_at(split_at);
                self.stream_monotonic_batch(partition, head, head_first_key, head_last_key)?;
                self.retire_sorted_sealer(partition)?;
                self.stream_monotonic_batch(partition, tail, tail_first_key, tail_last_key)
            }
            BatchOrder::Unsorted => {
                self.retire_sorted_sealer(partition)?;
                let state = self
                    .sorted_partitions
                    .get_mut(partition)
                    .expect("sorted partition state exists");
                state.unsorted_batch_count = state.unsorted_batch_count.saturating_add(1);
                if state.unsorted_batch_count >= UNSORTED_FALLBACK_THRESHOLD {
                    state.force_sort_buffer = true;
                }
                self.push_to_fallback_sort_buffer(partition, slice)
            }
        }
    }

    /// Writes one globally sorted `batch` into `partition`'s active streaming
    /// Vortex sealer while preserving equal-key runs across file roll
    /// boundaries via `pending_roll_boundary`.
    ///
    /// Shared by both the in-memory `Direct` sorted path and interval-local
    /// overlap repair so equal-key boundary separation lives in one place.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError`] on sort-key inspection, memory-pool refusal,
    /// cancellation, or sealer failure.
    fn write_direct_sorted_batch_step(
        &mut self,
        partition: &PhysicalPartition,
        spec: &SortKeySpec,
        mut batch: ReservedBatch,
        pending_roll_boundary: &mut Option<ReservedKey>,
    ) -> Result<(), BulkIngestError> {
        if batch.batch.num_rows() == 0 {
            return Ok(());
        }
        // Chunk oversized single-batch outputs into granule-aligned slices so
        // small roll targets can still roll cleanly at key changes without
        // splitting equal-key groups.
        let mut work = std::collections::VecDeque::new();
        while batch.batch.num_rows() > SPILL_BLOCK_ROWS {
            let (head, tail) = batch.split_at(SPILL_BLOCK_ROWS);
            work.push_back(head);
            batch = tail;
        }
        work.push_back(batch);

        while let Some(current) = work.pop_front() {
            if current.batch.num_rows() == 0 {
                continue;
            }
            if let Some(boundary) = pending_roll_boundary.as_ref() {
                let split_idx = spec.first_row_strictly_greater_than(
                    &current.batch,
                    boundary,
                    &self.params.memory_pool,
                )?;
                if split_idx == 0 {
                    // Every row in `current` is strictly greater than
                    // `boundary`; safe to retire the current file now.
                    self.retire_streaming_sealer(partition)?;
                    *pending_roll_boundary = None;
                    let last_key = spec.last_key(&current.batch, &self.params.memory_pool)?;
                    if self.send_to_partition_sealer(partition, current)? {
                        *pending_roll_boundary = last_key;
                    }
                } else if split_idx == current.batch.num_rows() {
                    // Entire batch continues the equal-key run; keep in
                    // the current file and keep the roll pending.
                    let _ = self.send_to_partition_sealer(partition, current)?;
                } else {
                    // Equal-key run terminates mid-batch: keep `head`
                    // (`0..split_idx`) in the current file, retire it, and
                    // send `tail` (`split_idx..`) to a fresh file.
                    let (head, tail) = current.split_at(split_idx);
                    let _ = self.send_to_partition_sealer(partition, head)?;
                    self.retire_streaming_sealer(partition)?;
                    *pending_roll_boundary = None;
                    let tail_last_key = spec.last_key(&tail.batch, &self.params.memory_pool)?;
                    if self.send_to_partition_sealer(partition, tail)? {
                        *pending_roll_boundary = tail_last_key;
                    }
                }
            } else {
                let last_key = spec.last_key(&current.batch, &self.params.memory_pool)?;
                if self.send_to_partition_sealer(partition, current)? {
                    *pending_roll_boundary = last_key;
                }
            }
        }
        Ok(())
    }

    /// Writes globally sorted `batches` for `partition` in the in-memory
    /// `Direct` sorted path without ever cutting an output Vortex file in the
    /// middle of an equal-key run.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError`] on sort-key inspection, memory-pool refusal,
    /// cancellation, or sealer failure.
    fn write_direct_sorted_batches(
        &mut self,
        partition: &PhysicalPartition,
        spec: &SortKeySpec,
        batches: Vec<ReservedBatch>,
    ) -> Result<(), BulkIngestError> {
        let mut pending_roll_boundary: Option<ReservedKey> = None;
        for batch in batches {
            self.write_direct_sorted_batch_step(
                partition,
                spec,
                batch,
                &mut pending_roll_boundary,
            )?;
        }
        Ok(())
    }

    /// Removes `deleted` object keys from `self.params.uploaded_keys` once
    /// replaced provisional Vortex objects have been confirmed deleted from
    /// object storage.
    fn remove_deleted_uploaded_keys(&self, deleted: &[String]) {
        if deleted.is_empty() {
            return;
        }
        let deleted_set: HashSet<&str> = deleted.iter().map(String::as_str).collect();
        if let Ok(mut guard) = self.params.uploaded_keys.lock() {
            guard.retain(|key| !deleted_set.contains(key.as_str()));
        }
    }

    /// Repairs one connected overlapping component of [`SortedPiece`]s
    /// (provisional Vortex files and/or spilled runs) into globally disjoint
    /// sorted Vortex files via bounded k-way merge, deleting every replaced
    /// provisional Vortex object from object storage before returning so zero
    /// dead bytes remain.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError`] on cancellation, memory-pool/residency
    /// refusal, Vortex/IPC read failure, or sealer failure.
    fn repair_overlapping_component(
        &mut self,
        partition: &PhysicalPartition,
        spec: &SortKeySpec,
        schema: &arrow::datatypes::SchemaRef,
        pieces: Vec<SortedPiece>,
    ) -> Result<(), BulkIngestError> {
        let mut replaced_keys: Vec<String> = Vec::new();
        let mut overlap_inputs: Vec<OverlapMergeInput> = Vec::with_capacity(pieces.len());
        for piece in pieces {
            match piece {
                SortedPiece::Vortex(staged) => {
                    let staged = *staged;
                    replaced_keys.push(staged.object_key.clone());
                    overlap_inputs.push(OverlapMergeInput::Vortex(VortexMergeInput {
                        objects: Arc::clone(&self.params.objects),
                        runtime: self.params.runtime.clone(),
                        object_key: staged.object_key,
                        file_size: staged.file_size,
                        min_key: staged.min_key,
                        max_key: staged.max_key,
                        max_chunk_decoded_bytes: staged.max_chunk_decoded_bytes.max(1),
                    }));
                }
                SortedPiece::Spill(run) => {
                    overlap_inputs.push(OverlapMergeInput::Spill(run));
                }
            }
        }

        let memory_pool = Arc::clone(&self.params.memory_pool);
        let (_, merge_residency_bytes) = scaled_sort_budgets(&memory_pool);
        let cancel_flag = Arc::clone(&self.cancel_bridge.flag);
        let mut pending_roll_boundary: Option<ReservedKey> = None;

        merge_overlap_inputs(
            overlap_inputs,
            spec,
            schema,
            &memory_pool,
            merge_residency_bytes,
            &cancel_flag,
            |batch| {
                self.write_direct_sorted_batch_step(
                    partition,
                    spec,
                    batch,
                    &mut pending_roll_boundary,
                )
            },
        )?;
        drop(pending_roll_boundary);

        // Seal and settle all replacement Vortex files for this component
        // BEFORE deleting the replaced provisional Vortex objects.
        self.retire_streaming_sealer(partition)?;
        self.drain_sealing_handles(0)?;

        if !replaced_keys.is_empty() {
            let objects = Arc::clone(&self.params.objects);
            let (confirmed_deleted, first_error) = self
                .params
                .runtime
                .block_on(delete_replaced_provisional_objects(objects, replaced_keys));
            self.remove_deleted_uploaded_keys(&confirmed_deleted);
            if let Some((failed_key, error)) = first_error {
                return Err(BulkIngestError::Internal {
                    detail: format!(
                        "failed to delete replaced provisional Vortex object {failed_key} for {}: {error}",
                        self.params.table_fqn
                    ),
                });
            }
        }
        Ok(())
    }

    /// Reserves `bytes` from `self.params.memory_pool` under `consumer`,
    /// draining in-flight background sealers on recoverable `CapacityExceeded`
    /// backpressure before propagating the error.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] if the memory pool still
    /// refuses the reservation after all background sealers have drained, or
    /// propagates any sealer failure observed while draining.
    fn reserve_with_sealer_drain(
        &mut self,
        consumer: &str,
        bytes: usize,
    ) -> Result<MemoryReservation, BulkIngestError> {
        loop {
            match reserve_pool_bytes(&self.params.memory_pool, consumer, bytes) {
                Ok(res) => return Ok(res),
                Err(BulkIngestError::CapacityExceeded { .. })
                    if !self.staged_sealing_handles.is_empty() =>
                {
                    let target = self.staged_sealing_handles.len().saturating_sub(1);
                    self.drain_staged_sealing_handles(target)?;
                }
                Err(BulkIngestError::CapacityExceeded { .. })
                    if !self.sealing_handles.is_empty() =>
                {
                    let target = self.sealing_handles.len().saturating_sub(1);
                    self.drain_sealing_handles(target)?;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Validates, conforms, stamps, partitions, and transfers ownership of
    /// `reserved`'s [`MemoryPool`] reservation into either the per-partition
    /// streaming-Vortex sorted pipeline or the active unsorted streaming Vortex
    /// sealer.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError`] on reserved columns, schema mismatch,
    /// variant contract violation, memory pool refusal, partition cap overflow,
    /// Vortex encoding or object-store upload failure, or cancellation.
    fn write_batch(&mut self, reserved: ReservedBatch) -> Result<(), BulkIngestError> {
        reject_caller_reserved_columns(reserved.batch.schema().as_ref())?;

        // Reserve a conservative upper bound for newly allocated conformance
        // and managed-column stamping output before allocating, while `reserved`
        // stays charged through overlap.
        let num_rows = reserved.batch.num_rows();
        let managed_stamp_bound = num_rows.saturating_mul(256);
        let transform_bound =
            batch_buffer_bytes(&reserved.batch).saturating_add(managed_stamp_bound);
        let transform_ws =
            self.reserve_with_sealer_drain("bifrost-bulk-writer-transform", transform_bound)?;

        // Build or reuse the schema conformance plan for this batch shape.
        let conformed = match &self.conform_plan {
            Some((cached_schema, plan))
                if cached_schema.as_ref() == reserved.batch.schema().as_ref() =>
            {
                plan.apply(&reserved.batch)
                    .map_err(|error| map_scribe_error(&self.params.table_fqn, error))?
            }
            _ => {
                let plan = ConformPlan::build(
                    reserved.batch.schema().as_ref(),
                    &self.params.definition.schema,
                )
                .map_err(|error| map_scribe_error(&self.params.table_fqn, error))?;
                let applied = plan
                    .apply(&reserved.batch)
                    .map_err(|error| map_scribe_error(&self.params.table_fqn, error))?;
                self.conform_plan = Some((reserved.batch.schema(), plan));
                applied
            }
        };

        enforce_dynamic_variants(&conformed, &self.params.definition.schema)
            .map_err(|error| map_scribe_error(&self.params.table_fqn, error))?;

        let decode_ctx = DecodeContext {
            attribution: StampedAttribution::Frame(self.params.attribution),
            workload: self.params.workload.as_ref(),
            card_scope: None,
            dimensions: None,
            expected_schema_fingerprint: None,
            request_id: &self.params.request_id,
            receipt_micros: self.params.receipt_micros,
            definition: None,
            registered_schema: Some(&self.params.definition.schema),
            conform: None,
        };
        let stamped = stamp_correlation_columns(&conformed, &decode_ctx)
            .map_err(|error| map_scribe_error(&self.params.table_fqn, error))?;
        drop(conformed);
        let stamped =
            crate::tables::stamp_registered_field_ids(&stamped, &self.params.definition.schema)
                .map_err(|_| BulkIngestError::SchemaMismatch {
                    table: self.params.table_fqn.clone(),
                })?;
        // Attach governed charges to newly allocated transform/stamping columns
        // while preserving already-governed zero-copy caller columns without
        // double wrapping or re-validation, then release unused workspace and
        // the original input batch wrapper.
        let (stamped, stamped_backing_bytes) = govern_batch_preserving_governed_columns(
            stamped,
            &reserved,
            &self.params.memory_pool,
            "bifrost-bulk-writer-stamped",
            Some(transform_ws),
        )?;
        drop(reserved);

        let PartitionedBatches {
            slices: raw_slices,
            workspace: partition_ws,
        } = split_batch_by_physical_partition(
            &stamped,
            &self.params.definition,
            &self.params.memory_pool,
        )?;
        drop(stamped);

        // Zero-copy single-partition fast path: when `partition_ws.is_none()`,
        // every slice is a zero-copy clone of already-governed `stamped`, so
        // skip `try_new_vec_from_workspace` and reuse `stamped_backing_bytes`.
        let reserved_slices: Vec<(PhysicalPartition, ReservedBatch)> =
            if let Some(ws) = partition_ws {
                let (partitions, raw_batches): (Vec<_>, Vec<_>) = raw_slices.into_iter().unzip();
                let governed_batches = ReservedBatch::try_new_vec_from_workspace(
                    raw_batches,
                    &self.params.memory_pool,
                    "bifrost-bulk-writer-slice",
                    Some(ws),
                )?;
                partitions.into_iter().zip(governed_batches).collect()
            } else {
                raw_slices
                    .into_iter()
                    .map(|(partition, batch)| {
                        (
                            partition,
                            ReservedBatch::from_already_governed(batch, stamped_backing_bytes),
                        )
                    })
                    .collect()
            };

        let active_sort = requires_active_sort(&self.params.definition);
        for (partition, slice) in reserved_slices {
            if self.params.cancel.is_cancelled() {
                return Err(BulkIngestError::ShuttingDown);
            }
            if active_sort {
                self.write_sorted_batch(&partition, slice)?;
            } else {
                self.write_partition_slice(&partition, slice)?;
            }
        }
        Ok(())
    }

    /// Finalizes all sorted partitions (reusing disjoint provisional Vortex
    /// files directly with zero rewrite, running interval-local overlap repair
    /// only on overlapping key-interval components, and deleting replaced
    /// provisional objects before commit), seals all remaining open partition
    /// writers at EOF, and returns the finalized [`BulkWriteOutput`].
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::ShuttingDown`] on cancellation,
    /// [`BulkIngestError::InvalidStream`] when zero rows were written, or
    /// [`BulkIngestError::Internal`] when sorting, overlap repair, or sealing
    /// fails.
    fn finish(mut self, stream_ms: u64) -> Result<BulkWriteOutput, BulkIngestError> {
        let finish_start = Instant::now();

        // Retire every open provisional sorted sealer and drain all background
        // provisional sealers into their owning partition's `staged_files`.
        let sorted_keys: Vec<PhysicalPartition> = self.sorted_partitions.keys().cloned().collect();
        for partition in sorted_keys {
            if self.params.cancel.is_cancelled() {
                self.cancel_bridge.flag.store(true, Ordering::Release);
                return Err(BulkIngestError::ShuttingDown);
            }
            self.retire_sorted_sealer(&partition)?;
        }
        self.drain_staged_sealing_handles(0)?;

        let sorted_partitions = std::mem::take(&mut self.sorted_partitions);
        for (partition, state) in sorted_partitions {
            if self.params.cancel.is_cancelled() {
                self.cancel_bridge.flag.store(true, Ordering::Release);
                return Err(BulkIngestError::ShuttingDown);
            }
            let SortedPartitionState {
                spec,
                schema,
                staged_files,
                sort_buffer,
                ..
            } = state;

            // Pure unsorted path (zero provisional Vortex files staged): keep
            // the exact bounded external-sort spill+merge pipeline.
            if staged_files.is_empty() {
                if let Some(buffer) = sort_buffer {
                    match buffer.into_finish_plan(self.sealer_limit, &self.cancel_bridge.flag)? {
                        PartitionFinishPlan::Direct { spec, batches } => {
                            self.write_direct_sorted_batches(&partition, &spec, batches)?;
                            self.retire_streaming_sealer(&partition)?;
                            self.drain_sealing_handles(0)?;
                        }
                        PartitionFinishPlan::ParallelDisjoint {
                            spec,
                            schema,
                            runs,
                            shards,
                            spill_drain_ms,
                            plan_ms,
                        } => {
                            tracing::info!(
                                table = %self.params.table_fqn,
                                bulk_op_id = %self.params.bulk_op_id,
                                stream_ms,
                                spill_drain_ms,
                                plan_ms,
                                runs = runs.len(),
                                shards = shards.len(),
                                sealer_limit = self.sealer_limit,
                                effective_cpu = self.params.effective_cpu,
                                "bulk load partition finish plan ready"
                            );
                            self.retire_streaming_sealer(&partition)?;

                            let mut merge_guard = MergeWorkerGuard::with_runtime(
                                self.params.cancel.clone(),
                                &self.params.runtime,
                            );
                            for shard in shards {
                                if self.params.cancel.is_cancelled() {
                                    merge_guard.cancel_and_join_all();
                                    return Err(BulkIngestError::ShuttingDown);
                                }
                                let next_ord =
                                    self.next_ordinals.entry(partition.clone()).or_insert(0);
                                let ordinal = *next_ord;
                                *next_ord = next_ord.saturating_add(1);

                                let worker_spec = spec.clone_for_worker()?;
                                let handle =
                                    spawn_parallel_merge_sealer(ParallelMergeWorkerArgs {
                                        params: Arc::clone(&self.params),
                                        partition: partition.clone(),
                                        ordinal,
                                        schema: Arc::clone(&schema),
                                        spec: worker_spec,
                                        runs: runs.clone(),
                                        shard,
                                        worker_cancel: merge_guard.cancel_flag(),
                                        parallel_encode: true,
                                    })?;
                                merge_guard.push(handle);

                                if merge_guard.len() >= self.sealer_limit
                                    && let Some((part, ord, df, size)) =
                                        merge_guard.join_oldest()?
                                {
                                    self.total_rows =
                                        self.total_rows.saturating_add(df.record_count());
                                    self.total_bytes = self.total_bytes.saturating_add(size);
                                    self.completed_files.push((part, ord, df));
                                }
                            }
                            while merge_guard.len() > 0 {
                                if let Some((part, ord, df, size)) = merge_guard.join_oldest()? {
                                    self.total_rows =
                                        self.total_rows.saturating_add(df.record_count());
                                    self.total_bytes = self.total_bytes.saturating_add(size);
                                    self.completed_files.push((part, ord, df));
                                }
                            }
                        }
                    }
                }
                continue;
            }

            // Collect all staged provisional Vortex files plus any fallback
            // spilled runs and partition them into connected key-interval
            // components (touching endpoints `prev.max == next.min` are grouped
            // together to guarantee strict sibling disjointness).
            let mut pieces: Vec<SortedPiece> = staged_files
                .into_iter()
                .map(|staged| SortedPiece::Vortex(Box::new(staged)))
                .collect();
            if let Some(buffer) = sort_buffer {
                for run in buffer.into_spilled_runs(&self.cancel_bridge.flag)? {
                    pieces.push(SortedPiece::Spill(run));
                }
            }
            pieces.sort_unstable_by(|a, b| {
                a.min_key()
                    .cmp(b.min_key())
                    .then_with(|| a.max_key().cmp(b.max_key()))
            });

            let mut components: Vec<Vec<SortedPiece>> = Vec::new();
            for piece in pieces {
                let overlaps_prev = components.last().is_some_and(|comp: &Vec<SortedPiece>| {
                    comp.iter()
                        .any(|existing| piece.min_key() <= existing.max_key())
                });
                if overlaps_prev {
                    components
                        .last_mut()
                        .expect("non-empty components")
                        .push(piece);
                } else {
                    components.push(vec![piece]);
                }
            }

            let mut reused_vortex_files = 0_usize;
            let mut repaired_components = 0_usize;
            for mut component in components {
                if self.params.cancel.is_cancelled() {
                    self.cancel_bridge.flag.store(true, Ordering::Release);
                    return Err(BulkIngestError::ShuttingDown);
                }
                if component.len() == 1 && matches!(component[0], SortedPiece::Vortex(_)) {
                    let Some(SortedPiece::Vortex(staged)) = component.pop() else {
                        unreachable!("checked single Vortex component");
                    };
                    let staged = *staged;
                    self.total_rows = self
                        .total_rows
                        .saturating_add(staged.data_file.record_count());
                    self.total_bytes = self.total_bytes.saturating_add(staged.file_size);
                    self.completed_files
                        .push((staged.partition, staged.ordinal, staged.data_file));
                    reused_vortex_files += 1;
                } else {
                    self.repair_overlapping_component(&partition, &spec, &schema, component)?;
                    repaired_components += 1;
                }
            }
            tracing::info!(
                table = %self.params.table_fqn,
                bulk_op_id = %self.params.bulk_op_id,
                stream_ms,
                reused_vortex_files,
                repaired_components,
                "bulk load streaming-Vortex partition finalized"
            );
        }

        let open_partitions: Vec<PhysicalPartition> = self.open_sealers.keys().cloned().collect();
        for partition in open_partitions {
            if self.params.cancel.is_cancelled() {
                return Err(BulkIngestError::ShuttingDown);
            }
            self.retire_streaming_sealer(&partition)?;
        }
        self.drain_sealing_handles(0)?;

        self.completed_files
            .sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let data_files: Vec<DataFile> = std::mem::take(&mut self.completed_files)
            .into_iter()
            .map(|(_, _, df)| df)
            .collect();

        if self.total_rows == 0 || data_files.is_empty() {
            return Err(BulkIngestError::InvalidStream {
                detail: "Arrow IPC stream contained zero rows".to_owned(),
            });
        }

        let finish_ms = u64::try_from(finish_start.elapsed().as_millis()).unwrap_or(u64::MAX);
        tracing::info!(
            table = %self.params.table_fqn,
            bulk_op_id = %self.params.bulk_op_id,
            stream_ms,
            finish_ms,
            rows_loaded = self.total_rows,
            bytes_written = self.total_bytes,
            data_files = data_files.len(),
            "bulk load writer completed"
        );

        Ok(BulkWriteOutput {
            data_files,
            rows_loaded: self.total_rows,
            bytes_written: self.total_bytes,
        })
    }
}

impl Drop for BulkWriterState {
    fn drop(&mut self) {
        if !self.sorted_partitions.is_empty() || !self.staged_sealing_handles.is_empty() {
            self.cancel_bridge.flag.store(true, Ordering::Release);
            self.params.cancel.cancel();
            for (_, mut state) in std::mem::take(&mut self.sorted_partitions) {
                if let Some(active) = state.active_sealer.take() {
                    drop(active.sealer.tx);
                    let _ = active.sealer.handle.join();
                }
                drop(state.sort_buffer.take());
            }
            for staged_handle in std::mem::take(&mut self.staged_sealing_handles) {
                let _ = staged_handle.handle.join();
            }
        }
        if !self.open_sealers.is_empty() || !self.sealing_handles.is_empty() {
            self.params.cancel.cancel();
            let open = std::mem::take(&mut self.open_sealers);
            for (_, sealer) in open {
                drop(sealer.tx);
                let _ = sealer.handle.join();
            }
            for handle in std::mem::take(&mut self.sealing_handles) {
                let _ = handle.join();
            }
        }
    }
}

/// Runs the synchronous bulk-load write pipeline on a blocking thread.
///
/// Streams incoming non-empty batches directly to per-partition Vortex writers
/// with local cost-based BtrBlocks codecs, rolling files sequentially when
/// `writer.estimated_size() >= params.roll_target_bytes` and sealing all open
/// writers at EOF.
///
/// # Errors
///
/// Returns [`BulkIngestError`] on reserved columns, schema mismatch, variant
/// contract violation, partition cap overflow, Vortex encoding or object-store
/// upload failure, cancellation, or an empty 0-row stream.
pub(crate) fn run_bulk_writer(
    mut rx: mpsc::Receiver<ReservedBatch>,
    params: BulkWriterParams,
) -> Result<BulkWriteOutput, BulkIngestError> {
    let mut state = BulkWriterState::new(params);
    let stream_start = Instant::now();

    while let Some(reserved) = rx.blocking_recv() {
        if state.params.cancel.is_cancelled() {
            return Err(BulkIngestError::ShuttingDown);
        }
        if reserved.batch.num_rows() == 0 {
            continue;
        }
        state.write_batch(reserved)?;
    }

    if state.params.cancel.is_cancelled() {
        return Err(BulkIngestError::ShuttingDown);
    }

    let stream_ms = u64::try_from(stream_start.elapsed().as_millis()).unwrap_or(u64::MAX);
    state.finish(stream_ms)
}

/// Materialized per-partition slices paired with the pre-reserved workspace
/// that backs their transfer into governed [`ReservedBatch`] siblings.
struct PartitionedBatches {
    /// Partition-tagged `RecordBatch` slices ready for shared workspace transfer.
    slices: Vec<(PhysicalPartition, RecordBatch)>,
    /// Pre-reserved workspace covering `take` output allocations when copies
    /// were materialized.
    workspace: Option<MemoryReservation>,
}

/// Splits `batch` into one sub-batch per distinct [`PhysicalPartition`],
/// reserving row-index scratch and multi-partition `take` output workspace
/// from `memory_pool` prior to allocating sibling partition batches.
///
/// Fast-paths single-partition batches with zero row copying.
///
/// # Errors
///
/// Returns [`BulkIngestError::CapacityExceeded`] when `memory_pool` refuses
/// partition scratch or output reservations, [`BulkIngestError::InvalidStream`]
/// when any row has a null or out-of-range partition key, or
/// [`BulkIngestError::Internal`] on Arrow `take` failure.
fn split_batch_by_physical_partition(
    batch: &RecordBatch,
    definition: &TableDefinition,
    memory_pool: &Arc<dyn MemoryPool>,
) -> Result<PartitionedBatches, BulkIngestError> {
    if batch.num_rows() == 0 {
        return Ok(PartitionedBatches {
            slices: Vec::new(),
            workspace: None,
        });
    }
    // O(1) fast path when the table partitions solely by the server-stamped
    // constant `wyrd_ingested_at` column: every row in the batch shares row 0's
    // physical partition with zero per-row BTreeMap/Vec<u32> allocation.
    if definition.layout.time_column() == wyrd_spec::vala::WYRD_INGESTED_AT
        && definition.layout.partition_by().len() == 1
    {
        let first_row = batch.slice(0, 1);
        let row_parts = definition
            .partition_scheme
            .rows(&first_row)
            .map_err(|error| BulkIngestError::InvalidStream {
                detail: format!("partition column evaluation failed: {error}"),
            })?;
        let partition = row_parts
            .partition(0)
            .ok_or_else(|| BulkIngestError::InvalidStream {
                detail: "null or out-of-range partition timestamp in Arrow IPC batch".to_owned(),
            })?;
        return Ok(PartitionedBatches {
            slices: vec![(partition, batch.clone())],
            workspace: None,
        });
    }

    let num_rows = batch.num_rows();
    let index_scratch_bytes = num_rows.saturating_mul(std::mem::size_of::<u32>());
    let partition_ws = reserve_pool_bytes(
        memory_pool,
        "bifrost-bulk-writer-partition",
        index_scratch_bytes,
    )?;

    let row_parts = definition.partition_scheme.rows(batch).map_err(|error| {
        BulkIngestError::InvalidStream {
            detail: format!("partition column evaluation failed: {error}"),
        }
    })?;
    let mut groups: BTreeMap<PhysicalPartition, Vec<u32>> = BTreeMap::new();
    for idx in 0..row_parts.len() {
        let partition = row_parts
            .partition(idx)
            .ok_or_else(|| BulkIngestError::InvalidStream {
                detail: "null or out-of-range partition timestamp in Arrow IPC batch".to_owned(),
            })?;
        let idx_u32 = u32::try_from(idx).map_err(|_| BulkIngestError::Internal {
            detail: "batch row index exceeds u32".to_owned(),
        })?;
        groups.entry(partition).or_default().push(idx_u32);
    }

    if groups.len() == 1 {
        let (partition, _) = groups
            .into_iter()
            .next()
            .expect("single-element map has one entry");
        drop(partition_ws);
        return Ok(PartitionedBatches {
            slices: vec![(partition, batch.clone())],
            workspace: None,
        });
    }

    // Reserve conservative output bytes across ALL materialized sibling
    // partitions + per-partition buffer alignment/offset overhead + `take`
    // index scratch BEFORE allocating any sibling batch.
    let per_part_overhead = batch.num_columns().saturating_mul(64).saturating_add(64);
    let take_bound = batch_buffer_bytes(batch)
        .saturating_add(groups.len().saturating_mul(per_part_overhead))
        .saturating_add(index_scratch_bytes);
    if take_bound > partition_ws.size() {
        partition_ws
            .try_grow(take_bound - partition_ws.size())
            .map_err(|error| BulkIngestError::CapacityExceeded {
                detail: format!("bifrost-bulk-writer-partition memory limit reached: {error}"),
            })?;
    }

    let mut slices = Vec::with_capacity(groups.len());
    for (partition, indices) in groups {
        let idx_array = arrow::array::UInt32Array::from(indices);
        let columns = batch
            .columns()
            .iter()
            .map(|col| take(col.as_ref(), &idx_array, None))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| BulkIngestError::Internal {
                detail: format!("slice batch by partition: {error}"),
            })?;
        let sub_batch = RecordBatch::try_new(batch.schema(), columns).map_err(|error| {
            BulkIngestError::Internal {
                detail: format!("construct partitioned batch: {error}"),
            }
        })?;
        slices.push((partition, sub_batch));
    }
    Ok(PartitionedBatches {
        slices,
        workspace: Some(partition_ws),
    })
}

/// Opens a new [`OpenPartitionWriter`] streaming directly to object storage via
/// [`RemoteObjectSink`].
///
/// # Errors
///
/// Returns [`BulkIngestError::CapacityExceeded`] when the memory pool cannot
/// reserve multipart upload buffers, or [`BulkIngestError::Internal`] when the
/// object key or Vortex writer cannot be opened.
fn open_partition_writer(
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

/// Seals `open_writer`, completes its multipart upload, tracks the uploaded
/// object key for cleanup, and builds its Iceberg [`DataFile`].
///
/// # Errors
///
/// Returns [`BulkIngestError::Internal`] when Vortex finalization, multipart
/// completion, or Iceberg `DataFile` construction fails.
fn seal_partition_writer(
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
fn relativize_uri(warehouse_prefix: &str, uri: &str) -> Result<String, BulkIngestError> {
    let trimmed = warehouse_prefix.trim_end_matches('/');
    let relative = uri
        .strip_prefix(trimmed)
        .and_then(|rest| rest.strip_prefix('/'))
        .ok_or_else(|| BulkIngestError::Internal {
            detail: format!("bulk object URI {uri} is outside warehouse {trimmed}"),
        })?;
    Ok(relative.to_owned())
}

/// Deletes every replaced provisional Vortex object in `keys` after overlap
/// repair has settled its replacement files.
///
/// Returns `(confirmed_deleted, first_error)`. Only keys whose deletion
/// succeeded or returned [`object_store::Error::NotFound`] are included in
/// `confirmed_deleted`; any key whose deletion failed is omitted so callers
/// retain it in `uploaded_keys` for abort-path cleanup and fail publication
/// rather than leaving dead provisional objects behind.
async fn delete_replaced_provisional_objects(
    objects: Arc<dyn ObjectStore>,
    keys: Vec<String>,
) -> (Vec<String>, Option<(String, object_store::Error)>) {
    let mut confirmed_deleted = Vec::with_capacity(keys.len());
    let mut first_error = None;
    for key in keys {
        let path = object_store::path::Path::from(key.as_str());
        match objects.delete(&path).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => {
                confirmed_deleted.push(key);
            }
            Err(error) => {
                tracing::warn!(
                    object_key = %key,
                    error = %error,
                    "failed to delete replaced provisional Vortex object after overlap repair"
                );
                if first_error.is_none() {
                    first_error = Some((key, error));
                }
            }
        }
    }
    (confirmed_deleted, first_error)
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
fn map_scribe_error(table_fqn: &str, error: ScribeError) -> BulkIngestError {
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

/// Resolves the target file size in bytes from Iceberg table metadata,
/// falling back to `default_target_file_size_bytes` when unset.
#[must_use]
pub(crate) fn resolve_target_file_size_bytes(
    metadata: &iceberg::spec::TableMetadata,
    default_target_file_size_bytes: u64,
) -> u64 {
    metadata
        .properties()
        .get(iceberg::spec::TableProperties::PROPERTY_WRITE_TARGET_FILE_SIZE_BYTES)
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|&bytes| bytes > 0)
        .unwrap_or(default_target_file_size_bytes)
}

#[cfg(test)]
mod tests {
    use arrow::datatypes::{DataType, Field, Schema};
    use wyrd_spec::vala::api::{
        NullOrderWire, PartitionFieldWire, PartitionTransformWire, PhysicalLayoutWire,
        SortDirectionWire, SortKeyWire,
    };
    use wyrd_spec::vala::ids::TableVersion;
    use wyrd_spec::vala::{WYRD_INGESTED_AT, WYRD_REQUEST_ID};

    use super::*;
    use crate::catalog::PartitionScheme;
    use crate::catalog::layout::PhysicalLayout;

    /// `roll_target_bytes` computes `target * 7 / 8` without overflow and
    /// produces `~1.75 GiB` on Forge's `2 GiB` default.
    #[test]
    fn roll_target_bytes_computes_seven_eighths() {
        let two_gib: u64 = 2 * 1024 * 1024 * 1024;
        assert_eq!(roll_target_bytes(two_gib), 1_879_048_192);
        assert_eq!(roll_target_bytes(800), 700);
        assert_eq!(roll_target_bytes(1), 1);
        assert_eq!(roll_target_bytes(0), 1);
    }

    /// Custom `sort_keys` and the default `wyrd_ingested_at` layout both pass
    /// bulk-load policy validation when every referenced column exists.
    #[test]
    fn custom_sort_keys_accepted() {
        let iceberg_schema = Arc::new(
            iceberg::spec::Schema::builder()
                .with_schema_id(0)
                .with_fields(vec![
                    iceberg::spec::NestedField::required(
                        1,
                        WYRD_INGESTED_AT,
                        iceberg::spec::Type::Primitive(iceberg::spec::PrimitiveType::Timestamptz),
                    )
                    .into(),
                    iceberg::spec::NestedField::required(
                        2,
                        "user_id",
                        iceberg::spec::Type::Primitive(iceberg::spec::PrimitiveType::Long),
                    )
                    .into(),
                ])
                .build()
                .expect("iceberg schema builds"),
        );
        let arrow_schema =
            iceberg::arrow::schema_to_arrow_schema(&iceberg_schema).expect("arrow schema");
        let make_def = |sort_keys: Vec<SortKeyWire>| {
            let wire = PhysicalLayoutWire {
                time_column: None,
                partition_by: vec![PartitionFieldWire {
                    column: WYRD_INGESTED_AT.to_owned(),
                    transform: PartitionTransformWire::Day,
                    buckets: None,
                    width: None,
                }],
                sort_keys,
                bloom_columns: Vec::new(),
            };
            let layout =
                PhysicalLayout::resolve("bifrost.datasets.events", &arrow_schema, Some(&wire))
                    .expect("layout builds");
            let partition_scheme = PartitionScheme::of_wire(&wire, 0).expect("scheme builds");
            TableDefinition {
                table_version: TableVersion::INITIAL,
                spec_id: 0,
                sort_order_id: 1,
                schema: Arc::clone(&iceberg_schema),
                layout,
                partition_scheme,
            }
        };

        let default_unsorted = make_def(Vec::new());
        assert!(validate_bulk_table_policy("bifrost.datasets.events", &default_unsorted).is_ok());

        let sorted = make_def(vec![SortKeyWire {
            column: "user_id".to_owned(),
            direction: SortDirectionWire::Asc,
            null_order: NullOrderWire::Last,
        }]);
        assert!(validate_bulk_table_policy("bifrost.datasets.events", &sorted).is_ok());
    }

    /// Caller-supplied `wyrd_*` or managed columns are rejected with
    /// `ReservedColumn`, and duplicate columns are rejected with `InvalidStream`.
    #[test]
    fn reserved_and_duplicate_columns_rejected() {
        let ok_schema = Schema::new(vec![
            Field::new("event_time", DataType::Int64, false),
            Field::new("value", DataType::Utf8, true),
        ]);
        assert!(reject_caller_reserved_columns(&ok_schema).is_ok());

        for reserved in [
            WYRD_INGESTED_AT,
            WYRD_REQUEST_ID,
            "wyrd_custom_col",
            "run_id",
        ] {
            let bad = Schema::new(vec![
                Field::new("event_time", DataType::Int64, false),
                Field::new(reserved, DataType::Utf8, true),
            ]);
            let err =
                reject_caller_reserved_columns(&bad).expect_err("reserved column must be rejected");
            assert!(
                matches!(err, BulkIngestError::ReservedColumn { ref column } if column == reserved),
                "expected ReservedColumn({reserved}), got {err:?}"
            );
        }

        let dup = Schema::new(vec![
            Field::new("value", DataType::Utf8, true),
            Field::new("value", DataType::Utf8, true),
        ]);
        let err = reject_caller_reserved_columns(&dup).expect_err("duplicate must be rejected");
        assert!(matches!(err, BulkIngestError::InvalidStream { .. }));
    }

    /// When one parallel merge worker returns an error, [`MergeWorkerGuard`]
    /// signals cancellation to every sibling worker and joins all of them
    /// before returning the error.
    #[test]
    fn merge_worker_guard_cancels_and_joins_all_siblings_on_error() {
        let parent_cancel = CancellationToken::new();
        let mut guard = MergeWorkerGuard::new(parent_cancel.clone());
        let cancel_flag = guard.cancel_flag();

        // Worker 0 fails immediately.
        let failing = std::thread::spawn(|| -> MergeSealerOutcome {
            Err(BulkIngestError::Internal {
                detail: "simulated merge worker failure".to_owned(),
            })
        });
        guard.push(failing);

        // Sibling workers 1..=3 spin on `cancel_flag` and record when they exit.
        let mut sibling_exited = Vec::new();
        for _ in 0..3 {
            let flag = Arc::clone(&cancel_flag);
            let exited = Arc::new(AtomicBool::new(false));
            let exited_clone = Arc::clone(&exited);
            let handle = std::thread::spawn(move || -> MergeSealerOutcome {
                while !flag.load(Ordering::Acquire) {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                // Brief work after observing cancel to prove the guard actually
                // waits for join rather than returning immediately after setting
                // the flag.
                std::thread::sleep(std::time::Duration::from_millis(15));
                exited_clone.store(true, Ordering::Release);
                Err(BulkIngestError::ShuttingDown)
            });
            guard.push(handle);
            sibling_exited.push(exited);
        }

        let err = guard
            .join_oldest()
            .expect_err("failing worker error must propagate");
        assert!(matches!(err, BulkIngestError::Internal { .. }));
        assert!(
            cancel_flag.load(Ordering::Acquire),
            "guard must set worker cancel flag"
        );
        assert!(
            parent_cancel.is_cancelled(),
            "guard must cancel parent token"
        );
        assert_eq!(guard.len(), 0, "all sibling handles must be drained");
        for (idx, exited) in sibling_exited.iter().enumerate() {
            assert!(
                exited.load(Ordering::Acquire),
                "sibling worker {idx} must have been joined before join_oldest() returned"
            );
        }
    }

    /// Builds a test [`TableDefinition`] with `(group_key: Int64, payload: Utf8)`
    /// plus managed columns and `sort_keys = [group_key ASC]`.
    fn sorted_test_table_definition() -> Arc<TableDefinition> {
        let wire = PhysicalLayoutWire {
            time_column: None,
            partition_by: vec![PartitionFieldWire {
                column: WYRD_INGESTED_AT.to_owned(),
                transform: PartitionTransformWire::Day,
                buckets: None,
                width: None,
            }],
            sort_keys: vec![SortKeyWire {
                column: "group_key".to_owned(),
                direction: SortDirectionWire::Asc,
                null_order: NullOrderWire::Last,
            }],
            bloom_columns: Vec::new(),
        };
        let iceberg_schema = Arc::new(
            crate::tables::iceberg_schema_for(&Schema::new(
                crate::tables::managed_columns::ensure_managed_columns(vec![
                    Field::new("group_key", DataType::Int64, false),
                    Field::new("payload", DataType::Utf8, false),
                ]),
            ))
            .expect("build iceberg schema"),
        );
        let arrow_schema =
            iceberg::arrow::schema_to_arrow_schema(&iceberg_schema).expect("arrow schema");
        let layout =
            PhysicalLayout::resolve("bifrost.datasets.direct_sorted", &arrow_schema, Some(&wire))
                .expect("resolve layout");
        let partition_scheme = PartitionScheme::of_wire(&wire, 0).expect("partition scheme");
        Arc::new(TableDefinition {
            table_version: TableVersion::INITIAL,
            spec_id: 0,
            sort_order_id: 1,
            schema: iceberg_schema,
            layout,
            partition_scheme,
        })
    }

    /// In the `Direct` sorted path, rolling a Vortex file must never split an
    /// equal-key run across sibling files: equal keys stay together in one file,
    /// sibling files have strictly disjoint `[min_key, max_key]` ranges, and
    /// `pool.reserved()` returns to `0` on completion.
    #[test]
    fn direct_sorted_path_preserves_equal_key_runs_across_file_roll_boundaries() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build tokio runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn ObjectStore> = Arc::new(
            object_store::local::LocalFileSystem::new_with_prefix(dir.path())
                .expect("local object store"),
        );
        let pool = crate::resources::bounded_memory_pool(64 << 20);
        let definition = sorted_test_table_definition();
        let bulk_op_id = Uuid::now_v7();
        let warehouse = format!("file://{}", dir.path().display());
        let table_location = format!("{warehouse}/tables/direct_sorted");

        let params = BulkWriterParams {
            tenant: DataTenantId::new_v7(),
            table_fqn: "bifrost.datasets.direct_sorted".to_owned(),
            table_location,
            warehouse_prefix: warehouse,
            definition,
            bulk_op_id,
            attribution: Attribution::unresolved(),
            workload: None,
            request_id: RequestId::now_v7(),
            receipt_micros: 1_700_000_000_000_000,
            // Tiny roll threshold so multiple Vortex files roll during the
            // Direct sorted write.
            roll_target_bytes: 1,
            max_open_partitions: 8,
            objects: Arc::clone(&store),
            runtime: rt.handle().clone(),
            memory_pool: Arc::clone(&pool),
            uploaded_keys: Arc::new(Mutex::new(Vec::new())),
            cancel: CancellationToken::new(),
            effective_cpu: 4,
        };

        let user_schema = Arc::new(Schema::new(vec![
            Field::new("group_key", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let make_batch = |keys: &[i64]| -> ReservedBatch {
            let payloads: Vec<String> = keys
                .iter()
                .enumerate()
                .map(|(i, k)| format!("k{k}-row-{i:04}-{}", "x".repeat(48)))
                .collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&user_schema),
                vec![
                    Arc::new(arrow::array::Int64Array::from(keys.to_vec())),
                    Arc::new(arrow::array::StringArray::from(payloads)),
                ],
            )
            .expect("build test batch");
            ReservedBatch::try_new(batch, &pool, "test-direct-sorted").expect("reserve batch")
        };

        // Construct sorted multi-batch input where equal-key runs intentionally
        // span batch boundaries (key 10 spans batches 0..2, key 20 spans 2..4,
        // key 30 spans 4..5).
        let (tx, rx) = mpsc::channel(16);
        let batches = vec![
            make_batch(&[10; 256]),
            make_batch(&[10; 256]),
            make_batch(&[&[10; 128][..], &[20; 128][..]].concat()),
            make_batch(&[20; 256]),
            make_batch(&[&[20; 128][..], &[30; 128][..]].concat()),
            make_batch(&[&[30; 128][..], &[40; 128][..]].concat()),
            make_batch(&[50; 256]),
        ];
        for b in batches {
            tx.blocking_send(b).expect("send batch");
        }
        drop(tx);

        let output = run_bulk_writer(rx, params).expect("direct sorted bulk write succeeds");
        assert_eq!(output.rows_loaded, 256 * 7);
        assert!(
            output.data_files.len() >= 2,
            "expected multiple rolled files, got {}",
            output.data_files.len()
        );
        assert_eq!(
            pool.reserved(),
            0,
            "pool.reserved() must return to 0 after Direct sorted completion"
        );

        // Read every written Vortex file directly and verify physical sort order
        // and strict sibling disjointness (`file[i].max_key < file[i+1].min_key`).
        let mut file_ranges: Vec<(i64, i64, usize)> = Vec::new();
        for df in &output.data_files {
            let rel = relativize_uri(&format!("file://{}", dir.path().display()), df.file_path())
                .expect("relativize");
            let full_path = dir.path().join(rel);
            let run = crate::vortex::SealedRun::open_recovered(&full_path)
                .expect("open written vortex file");
            let mut file_keys = Vec::new();
            for batch in run.into_batches(None, 1024).expect("plan vortex scan") {
                let batch = batch.expect("decode vortex batch");
                let idx = batch
                    .schema()
                    .index_of("group_key")
                    .expect("group_key column");
                let col = batch
                    .column(idx)
                    .as_any()
                    .downcast_ref::<arrow::array::Int64Array>()
                    .expect("Int64Array");
                for i in 0..col.len() {
                    file_keys.push(col.value(i));
                }
            }
            assert!(!file_keys.is_empty(), "written file must be non-empty");
            for w in file_keys.windows(2) {
                assert!(
                    w[0] <= w[1],
                    "physical rows inside file must be non-decreasing: {} > {}",
                    w[0],
                    w[1]
                );
            }
            file_ranges.push((
                *file_keys.first().expect("non-empty"),
                *file_keys.last().expect("non-empty"),
                file_keys.len(),
            ));
        }

        file_ranges.sort_by_key(|(lo, _, _)| *lo);
        for w in file_ranges.windows(2) {
            assert!(
                w[0].1 < w[1].0,
                "sibling files must be strictly disjoint (equal keys must never split): prev_max={} vs next_min={}",
                w[0].1,
                w[1].0
            );
        }
    }

    /// Mid-stream cancellation of `run_bulk_writer` releases all held
    /// [`MemoryReservation`]s back to `pool.reserved() == 0`.
    #[test]
    fn writer_releases_memory_reservations_on_cancel_abort() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build tokio runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn ObjectStore> = Arc::new(
            object_store::local::LocalFileSystem::new_with_prefix(dir.path())
                .expect("local object store"),
        );
        let pool = crate::resources::bounded_memory_pool(64 << 20);
        let definition = sorted_test_table_definition();
        let cancel = CancellationToken::new();
        let warehouse = format!("file://{}", dir.path().display());

        let params = BulkWriterParams {
            tenant: DataTenantId::new_v7(),
            table_fqn: "bifrost.datasets.direct_sorted".to_owned(),
            table_location: format!("{warehouse}/tables/cancel_abort"),
            warehouse_prefix: warehouse,
            definition,
            bulk_op_id: Uuid::now_v7(),
            attribution: Attribution::unresolved(),
            workload: None,
            request_id: RequestId::now_v7(),
            receipt_micros: 1_700_000_000_000_000,
            roll_target_bytes: 1 << 20,
            max_open_partitions: 8,
            objects: store,
            runtime: rt.handle().clone(),
            memory_pool: Arc::clone(&pool),
            uploaded_keys: Arc::new(Mutex::new(Vec::new())),
            cancel: cancel.clone(),
            effective_cpu: 4,
        };

        let user_schema = Arc::new(Schema::new(vec![
            Field::new("group_key", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(
            user_schema,
            vec![
                Arc::new(arrow::array::Int64Array::from(vec![3, 1, 2])),
                Arc::new(arrow::array::StringArray::from(vec!["a", "b", "c"])),
            ],
        )
        .expect("build batch");
        let reserved = ReservedBatch::try_new(batch, &pool, "test-abort").expect("reserve");

        let (tx, rx) = mpsc::channel(4);
        tx.blocking_send(reserved).expect("send");
        cancel.cancel();
        drop(tx);

        let err = run_bulk_writer(rx, params).expect_err("cancelled writer must fail");
        assert!(matches!(err, BulkIngestError::ShuttingDown));
        assert_eq!(
            pool.reserved(),
            0,
            "pool.reserved() must return to 0 after cancel/abort"
        );
    }

    /// Actual in-flight cancellation while a background streaming sealer is
    /// actively processing batches settles all sealer threads before returning
    /// `ShuttingDown` and releases all memory reservations back to zero.
    #[test]
    fn in_flight_cancellation_settles_sealer_and_releases_reservations() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build tokio runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn ObjectStore> = Arc::new(
            object_store::local::LocalFileSystem::new_with_prefix(dir.path())
                .expect("local object store"),
        );
        let pool = crate::resources::bounded_memory_pool(128 << 20);
        let definition = sorted_test_table_definition();
        let cancel = CancellationToken::new();
        let warehouse = format!("file://{}", dir.path().display());

        let params = BulkWriterParams {
            tenant: DataTenantId::new_v7(),
            table_fqn: "bifrost.datasets.direct_sorted".to_owned(),
            table_location: format!("{warehouse}/tables/in_flight_cancel"),
            warehouse_prefix: warehouse,
            definition,
            bulk_op_id: Uuid::now_v7(),
            attribution: Attribution::unresolved(),
            workload: None,
            request_id: RequestId::now_v7(),
            receipt_micros: 1_700_000_000_000_000,
            roll_target_bytes: 1,
            max_open_partitions: 8,
            objects: store,
            runtime: rt.handle().clone(),
            memory_pool: Arc::clone(&pool),
            uploaded_keys: Arc::new(Mutex::new(Vec::new())),
            cancel: cancel.clone(),
            effective_cpu: 4,
        };

        let user_schema = Arc::new(Schema::new(vec![
            Field::new("group_key", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let (tx, rx) = mpsc::channel(4);
        let pool_for_sender = Arc::clone(&pool);
        let cancel_for_sender = cancel.clone();
        let writer_handle = std::thread::spawn(move || run_bulk_writer(rx, params));

        // Send first batch so `run_bulk_writer` actively processes it (not pre-cancelled).
        let batch1 = RecordBatch::try_new(
            Arc::clone(&user_schema),
            vec![
                Arc::new(arrow::array::Int64Array::from(vec![1_i64; 512])),
                Arc::new(arrow::array::StringArray::from(vec![
                    "in-flight".to_owned();
                    512
                ])),
            ],
        )
        .expect("build batch 1");
        let reserved1 =
            ReservedBatch::try_new(batch1, &pool_for_sender, "test-in-flight-1").expect("reserve");
        tx.blocking_send(reserved1).expect("send batch 1");

        // Wait briefly until the writer has consumed batch 1 into its sort buffer
        // (proving it is genuinely in-flight), then cancel before EOF.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while tx.capacity() < 4 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(
            pool.reserved() > 0,
            "in-flight writer must retain live memory charges before cancellation"
        );
        cancel_for_sender.cancel();
        drop(tx);

        let err = writer_handle
            .join()
            .expect("writer thread joins without panic")
            .expect_err("in-flight cancelled writer must fail");
        assert!(matches!(err, BulkIngestError::ShuttingDown));
        assert_eq!(
            pool.reserved(),
            0,
            "pool.reserved() must return to 0 after in-flight cancellation settles"
        );
    }

    /// Pauses real streaming sealer and parallel merge sealer workers after they
    /// accept work, and verifies success, cancellation, worker error, and
    /// worker panic controls: live charges stay observable while paused,
    /// descendant workers settle completely before uncommitted object cleanup
    /// starts, and `pool.reserved()` returns to `0`.
    #[test]
    fn r3_bulk_workers_settle_before_cleanup() {
        use std::fmt;
        use std::ops::Range;
        use std::sync::atomic::AtomicUsize;

        use async_trait::async_trait;
        use bytes::Bytes;
        use futures_util::StreamExt as _;
        use futures_util::stream::BoxStream;
        use object_store::{
            CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta,
            ObjectStore, PutMultipartOptions, PutOptions, PutPayload, PutResult, UploadPart,
            path::Path as ObjPath,
        };
        use tokio::sync::watch;

        /// Fault-injection behavior applied to one multipart upload ordinal in
        /// [`GatedStore`].
        #[derive(Clone, Copy)]
        enum WorkerAction {
            /// Complete immediately without waiting on the test gate so a
            /// sibling actually lands a durable object before another fails.
            SucceedImmediately,
            /// Pause until the test gate opens, then complete normally.
            Succeed,
            /// Pause until cancellation is signalled, then return an upload error.
            WaitForCancel,
            /// Pause until the test gate opens, then return an upload error.
            Fail,
            /// Pause until the test gate opens, then panic inside the worker.
            Panic,
        }

        /// Shared synchronization and observation state for [`GatedStore`].
        struct GatedState {
            /// Underlying local object store backing real multipart uploads and
            /// downstream deletions.
            inner: Arc<dyn ObjectStore>,
            /// Ordinal substring to fault-injection action mapping.
            action_by_ordinal: Mutex<Vec<(String, WorkerAction)>>,
            /// Gate released by the test after workers enter `complete()`.
            gate: CancellationToken,
            /// Count of workers that have entered `MultipartUpload::complete()`.
            entered: watch::Sender<usize>,
            /// Count of workers whose multipart upload has finished `Ok`.
            completed: watch::Sender<usize>,
            /// Object keys whose multipart upload actually finished `Ok`.
            completed_keys: Mutex<Vec<String>>,
            /// Number of multipart upload guards currently open.
            active_uploads: AtomicUsize,
            /// Number of active uploads observed when `delete_stream` ran.
            cleanup_saw_active: AtomicUsize,
            /// Total `delete_stream` invocations observed by cleanup.
            cleanup_calls: AtomicUsize,
            /// Object keys observed by `delete_stream` during cleanup.
            deleted_keys: Mutex<Vec<String>>,
            /// Shared bulk-load cancellation token.
            cancel: CancellationToken,
        }

        /// Test [`ObjectStore`] wrapper that pauses multipart uploads, tracks
        /// live upload guards, and records downstream cleanup deletions.
        struct GatedStore {
            /// Shared observation and fault-injection state.
            state: Arc<GatedState>,
        }

        impl fmt::Debug for GatedStore {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct("GatedStore").finish()
            }
        }

        impl fmt::Display for GatedStore {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("GatedStore")
            }
        }

        /// Guarded multipart upload handle that decrements
        /// [`GatedState::active_uploads`] on drop.
        struct GatedUpload {
            /// Inner local-store multipart upload.
            inner: Box<dyn MultipartUpload>,
            /// Shared store state.
            state: Arc<GatedState>,
            /// Relative object key for this upload.
            location: String,
            /// Fault-injection action assigned to this upload ordinal.
            action: WorkerAction,
            /// Whether `active_uploads` was incremented for this handle.
            counted_active: bool,
        }

        impl fmt::Debug for GatedUpload {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct("GatedUpload").finish()
            }
        }

        impl Drop for GatedUpload {
            fn drop(&mut self) {
                if self.counted_active {
                    self.state.active_uploads.fetch_sub(1, Ordering::AcqRel);
                }
            }
        }

        #[async_trait]
        impl MultipartUpload for GatedUpload {
            fn put_part(&mut self, data: PutPayload) -> UploadPart {
                self.inner.put_part(data)
            }

            async fn complete(&mut self) -> object_store::Result<PutResult> {
                // Worker has finished encoding and sealing Vortex buffers and is
                // now committing the multipart upload.
                self.state.entered.send_modify(|count| *count += 1);
                match self.action {
                    WorkerAction::SucceedImmediately => {
                        let res = self.inner.complete().await;
                        if res.is_ok() {
                            self.state
                                .completed_keys
                                .lock()
                                .expect("completed_keys lock")
                                .push(self.location.clone());
                            self.state.completed.send_modify(|count| *count += 1);
                        }
                        res
                    }
                    WorkerAction::Succeed => {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            self.state.gate.cancelled(),
                        )
                        .await;
                        let res = self.inner.complete().await;
                        if res.is_ok() {
                            self.state
                                .completed_keys
                                .lock()
                                .expect("completed_keys lock")
                                .push(self.location.clone());
                            self.state.completed.send_modify(|count| *count += 1);
                        }
                        res
                    }
                    WorkerAction::WaitForCancel => {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            self.state.cancel.cancelled(),
                        )
                        .await;
                        Err(object_store::Error::Generic {
                            store: "gated",
                            source: "cancelled during multipart complete".into(),
                        })
                    }
                    WorkerAction::Fail => {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            self.state.gate.cancelled(),
                        )
                        .await;
                        Err(object_store::Error::Generic {
                            store: "gated",
                            source: "injected worker upload error".into(),
                        })
                    }
                    WorkerAction::Panic => {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            self.state.gate.cancelled(),
                        )
                        .await;
                        panic!("injected worker panic during multipart complete");
                    }
                }
            }

            async fn abort(&mut self) -> object_store::Result<()> {
                self.inner.abort().await
            }
        }

        #[async_trait]
        impl ObjectStore for GatedStore {
            async fn put_opts(
                &self,
                location: &ObjPath,
                payload: PutPayload,
                opts: PutOptions,
            ) -> object_store::Result<PutResult> {
                self.state.inner.put_opts(location, payload, opts).await
            }

            async fn put_multipart_opts(
                &self,
                location: &ObjPath,
                opts: PutMultipartOptions,
            ) -> object_store::Result<Box<dyn MultipartUpload>> {
                let inner = self.state.inner.put_multipart_opts(location, opts).await?;
                let loc = location.to_string();
                let action = {
                    let rules = self.state.action_by_ordinal.lock().expect("action lock");
                    rules
                        .iter()
                        .find(|(needle, _)| loc.contains(needle))
                        .map_or(WorkerAction::Succeed, |(_, act)| *act)
                };
                self.state.active_uploads.fetch_add(1, Ordering::AcqRel);
                Ok(Box::new(GatedUpload {
                    inner,
                    state: Arc::clone(&self.state),
                    location: loc,
                    action,
                    counted_active: true,
                }))
            }

            async fn get_opts(
                &self,
                location: &ObjPath,
                options: GetOptions,
            ) -> object_store::Result<GetResult> {
                self.state.inner.get_opts(location, options).await
            }

            fn delete_stream(
                &self,
                locations: BoxStream<'static, object_store::Result<ObjPath>>,
            ) -> BoxStream<'static, object_store::Result<ObjPath>> {
                let active = self.state.active_uploads.load(Ordering::Acquire);
                if active > 0 {
                    self.state
                        .cleanup_saw_active
                        .fetch_add(active, Ordering::AcqRel);
                }
                self.state.cleanup_calls.fetch_add(1, Ordering::AcqRel);
                let state = Arc::clone(&self.state);
                let tracked = locations
                    .inspect(move |item| {
                        if let Ok(path) = item {
                            state
                                .deleted_keys
                                .lock()
                                .expect("deleted_keys lock")
                                .push(path.to_string());
                        }
                    })
                    .boxed();
                self.state.inner.delete_stream(tracked)
            }

            fn list(
                &self,
                prefix: Option<&ObjPath>,
            ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
                self.state.inner.list(prefix)
            }

            async fn list_with_delimiter(
                &self,
                prefix: Option<&ObjPath>,
            ) -> object_store::Result<ListResult> {
                self.state.inner.list_with_delimiter(prefix).await
            }

            async fn copy_opts(
                &self,
                from: &ObjPath,
                to: &ObjPath,
                options: CopyOptions,
            ) -> object_store::Result<()> {
                self.state.inner.copy_opts(from, to, options).await
            }

            async fn get_ranges(
                &self,
                location: &ObjPath,
                ranges: &[Range<u64>],
            ) -> object_store::Result<Vec<Bytes>> {
                self.state.inner.get_ranges(location, ranges).await
            }
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let mut failures: Vec<String> = Vec::new();
        let definition = sorted_test_table_definition();
        let user_schema = Arc::new(Schema::new(vec![
            Field::new("group_key", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));

        // Part 1: StreamingSealer controls (success, cancellation, error, panic).
        for (name, action, expect_ok) in [
            ("sealer-success", WorkerAction::Succeed, true),
            ("sealer-cancel", WorkerAction::WaitForCancel, false),
            ("sealer-error", WorkerAction::Fail, false),
            ("sealer-panic", WorkerAction::Panic, false),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let base_store: Arc<dyn ObjectStore> = Arc::new(
                object_store::local::LocalFileSystem::new_with_prefix(dir.path())
                    .expect("local store"),
            );
            let pool = crate::resources::bounded_memory_pool(128 << 20);
            let cancel = CancellationToken::new();
            let state = Arc::new(GatedState {
                inner: Arc::clone(&base_store),
                action_by_ordinal: Mutex::new(vec![("/00000-".to_owned(), action)]),
                gate: CancellationToken::new(),
                entered: watch::channel(0).0,
                completed: watch::channel(0).0,
                completed_keys: Mutex::new(Vec::new()),
                active_uploads: AtomicUsize::new(0),
                cleanup_saw_active: AtomicUsize::new(0),
                cleanup_calls: AtomicUsize::new(0),
                deleted_keys: Mutex::new(Vec::new()),
                cancel: cancel.clone(),
            });
            let gated_store: Arc<dyn ObjectStore> = Arc::new(GatedStore {
                state: Arc::clone(&state),
            });
            let uploaded_keys = Arc::new(Mutex::new(Vec::new()));
            let warehouse = format!("file://{}", dir.path().display());
            let params = BulkWriterParams {
                tenant: DataTenantId::new_v7(),
                table_fqn: "bifrost.datasets.direct_sorted".to_owned(),
                table_location: format!("{warehouse}/tables/{name}"),
                warehouse_prefix: warehouse,
                definition: Arc::clone(&definition),
                bulk_op_id: Uuid::now_v7(),
                attribution: Attribution::unresolved(),
                workload: None,
                request_id: RequestId::now_v7(),
                receipt_micros: 1_700_000_000_000_000,
                roll_target_bytes: 1 << 20,
                max_open_partitions: 8,
                objects: Arc::clone(&gated_store),
                runtime: rt.handle().clone(),
                memory_pool: Arc::clone(&pool),
                uploaded_keys: Arc::clone(&uploaded_keys),
                cancel: cancel.clone(),
                effective_cpu: 4,
            };

            let batch = RecordBatch::try_new(
                Arc::clone(&user_schema),
                vec![
                    Arc::new(arrow::array::Int64Array::from(vec![1_i64; 256])),
                    Arc::new(arrow::array::StringArray::from(vec![
                        "worker-check"
                            .to_owned();
                        256
                    ])),
                ],
            )
            .expect("build batch");
            let reserved = ReservedBatch::try_new(batch, &pool, "r3-worker-test").expect("reserve");
            let (tx, rx) = mpsc::channel(4);
            tx.blocking_send(reserved).expect("send batch");
            drop(tx);

            let writer_handle = std::thread::spawn(move || run_bulk_writer(rx, params));

            // Wait until the real sealer worker enters `complete()` after encoding.
            let mut entered_rx = state.entered.subscribe();
            rt.block_on(async {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    entered_rx.wait_for(|&count| count >= 1),
                )
                .await;
            });

            if *state.entered.borrow() == 0 {
                failures.push(format!("{name}: worker never entered paused complete()"));
            }
            let peak_while_live = pool.reserved();
            if peak_while_live == 0 {
                failures.push(format!(
                    "{name}: pool.reserved() was 0 while sealer worker was live"
                ));
            }
            if state.active_uploads.load(Ordering::Acquire) == 0 {
                failures.push(format!(
                    "{name}: active_uploads was 0 while sealer worker was paused"
                ));
            }

            match action {
                WorkerAction::WaitForCancel => cancel.cancel(),
                WorkerAction::SucceedImmediately
                | WorkerAction::Succeed
                | WorkerAction::Fail
                | WorkerAction::Panic => {
                    state.gate.cancel();
                }
            }

            let writer_result = writer_handle.join().expect("writer thread joins cleanly");
            if expect_ok && writer_result.is_err() {
                failures.push(format!("{name}: expected Ok, got {writer_result:?}"));
            } else if !expect_ok && writer_result.is_ok() {
                failures.push(format!("{name}: expected Err, got Ok"));
            }

            if state.active_uploads.load(Ordering::Acquire) != 0 {
                failures.push(format!(
                    "{name}: active_uploads = {} after run_bulk_writer returned",
                    state.active_uploads.load(Ordering::Acquire)
                ));
            }
            if !expect_ok {
                let keys = std::mem::take(&mut *uploaded_keys.lock().expect("keys"));
                if keys.is_empty() {
                    failures.push(format!(
                        "{name}: expected non-empty uploaded_keys for cleanup"
                    ));
                }
                rt.block_on(cleanup_uncommitted_objects(gated_store, keys));
                if state.cleanup_calls.load(Ordering::Acquire) == 0 {
                    failures.push(format!("{name}: expected at least one cleanup call"));
                }
                if state.cleanup_saw_active.load(Ordering::Acquire) != 0 {
                    failures.push(format!(
                        "{name}: cleanup observed {} still-active worker upload(s)",
                        state.cleanup_saw_active.load(Ordering::Acquire)
                    ));
                }
            }
            if pool.reserved() != 0 {
                failures.push(format!(
                    "{name}: pool.reserved() = {} after settlement/cleanup",
                    pool.reserved()
                ));
            }
        }

        // Part 2: Parallel merge sealer siblings (`MergeWorkerGuard` +
        // `spawn_parallel_merge_sealer`). Sibling 0 actually finishes an upload
        // before Sibling 2 fails, panics, or cancels while Sibling 1 is paused
        // in `complete()`. All active worker guards must settle before the
        // downstream cleanup hook deletes Sibling 0's already-uploaded object.
        for (name, sibling_action, trigger_cancel) in [
            ("merge-sibling-cancel", WorkerAction::WaitForCancel, true),
            ("merge-sibling-error", WorkerAction::Fail, false),
            ("merge-sibling-panic", WorkerAction::Panic, false),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let base_store: Arc<dyn ObjectStore> = Arc::new(
                object_store::local::LocalFileSystem::new_with_prefix(dir.path())
                    .expect("local store"),
            );
            let pool = crate::resources::bounded_memory_pool(128 << 20);
            let cancel = CancellationToken::new();
            let state = Arc::new(GatedState {
                inner: Arc::clone(&base_store),
                action_by_ordinal: Mutex::new(vec![
                    ("/00000-".to_owned(), WorkerAction::SucceedImmediately),
                    ("/00001-".to_owned(), WorkerAction::WaitForCancel),
                    ("/00002-".to_owned(), sibling_action),
                ]),
                gate: CancellationToken::new(),
                entered: watch::channel(0).0,
                completed: watch::channel(0).0,
                completed_keys: Mutex::new(Vec::new()),
                active_uploads: AtomicUsize::new(0),
                cleanup_saw_active: AtomicUsize::new(0),
                cleanup_calls: AtomicUsize::new(0),
                deleted_keys: Mutex::new(Vec::new()),
                cancel: cancel.clone(),
            });
            let gated_store: Arc<dyn ObjectStore> = Arc::new(GatedStore {
                state: Arc::clone(&state),
            });
            let uploaded_keys = Arc::new(Mutex::new(Vec::new()));
            let warehouse = format!("file://{}", dir.path().display());
            let params = Arc::new(BulkWriterParams {
                tenant: DataTenantId::new_v7(),
                table_fqn: "bifrost.datasets.direct_sorted".to_owned(),
                table_location: format!("{warehouse}/tables/{name}"),
                warehouse_prefix: warehouse,
                definition: Arc::clone(&definition),
                bulk_op_id: Uuid::now_v7(),
                attribution: Attribution::unresolved(),
                workload: None,
                request_id: RequestId::now_v7(),
                receipt_micros: 1_700_000_000_000_000,
                roll_target_bytes: 1 << 20,
                max_open_partitions: 8,
                objects: Arc::clone(&gated_store),
                runtime: rt.handle().clone(),
                memory_pool: Arc::clone(&pool),
                uploaded_keys: Arc::clone(&uploaded_keys),
                cancel: cancel.clone(),
                effective_cpu: 4,
            });

            // Build two real spilled runs and two disjoint shards.
            let stamped_schema = Arc::new(
                iceberg::arrow::schema_to_arrow_schema(&definition.schema).expect("stamped schema"),
            );
            let make_stamped_batch = |keys: &[i64], pad_len: usize| -> RecordBatch {
                let pad = "m".repeat(pad_len);
                let user_batch = RecordBatch::try_new(
                    Arc::clone(&user_schema),
                    vec![
                        Arc::new(arrow::array::Int64Array::from(keys.to_vec())),
                        Arc::new(arrow::array::StringArray::from(vec![pad; keys.len()])),
                    ],
                )
                .expect("user batch");
                let conform = ConformPlan::build(user_batch.schema().as_ref(), &definition.schema)
                    .expect("conform");
                let conformed = conform.apply(&user_batch).expect("apply");
                let decode_ctx = DecodeContext {
                    attribution: StampedAttribution::Frame(Attribution::unresolved()),
                    workload: None,
                    card_scope: None,
                    dimensions: None,
                    expected_schema_fingerprint: None,
                    request_id: &params.request_id,
                    receipt_micros: params.receipt_micros,
                    definition: None,
                    registered_schema: Some(&definition.schema),
                    conform: None,
                };
                let stamped = stamp_correlation_columns(&conformed, &decode_ctx).expect("stamp");
                crate::tables::stamp_registered_field_ids(&stamped, &definition.schema)
                    .expect("field ids")
            };
            let sort_keys = definition.layout.sort_keys();
            let spec = SortKeySpec::try_new(&params.table_fqn, &stamped_schema, sort_keys)
                .expect("sort spec");
            let mut sort_buf = PartitionSortBuffer::new(
                spec,
                Arc::clone(&stamped_schema),
                Arc::clone(&pool),
                1 << 20,
            );
            // Make each batch > 1 MiB so `push()` automatically spills two
            // overlapping sorted runs without touching private `spill_buffered_run`.
            let run1_keys: Vec<i64> = (0..512_i64).map(|i| i * 2).collect();
            let run2_keys: Vec<i64> = (0..512_i64).map(|i| i * 2 + 1).collect();
            let b1 = ReservedBatch::try_new(make_stamped_batch(&run1_keys, 2200), &pool, "m1")
                .expect("m1");
            let b2 = ReservedBatch::try_new(make_stamped_batch(&run2_keys, 2200), &pool, "m2")
                .expect("m2");
            sort_buf.push(b1).expect("push m1 auto-spills run 1");
            sort_buf.push(b2).expect("push m2 auto-spills run 2");
            let plan = sort_buf
                .into_finish_plan(1, &AtomicBool::new(false))
                .expect("finish plan");
            let (spec, runs) = match plan {
                PartitionFinishPlan::ParallelDisjoint { spec, runs, .. } => (spec, runs),
                PartitionFinishPlan::Direct { .. } => panic!("expected ParallelDisjoint"),
            };

            let sample_stamped = make_stamped_batch(&[1], 16);
            let partition = definition
                .partition_scheme
                .rows(&sample_stamped)
                .expect("partition rows")
                .partition(0)
                .expect("partition 0");

            // Three disjoint shards `[..300)`, `[300..650)`, and `[650..)` so
            // Sibling 0 actually finishes an upload while Siblings 1 and 2 run
            // concurrently and pause in `complete()`.
            let boundary_1 = spec
                .last_key(&make_stamped_batch(&[300], 16), &pool)
                .expect("boundary 1")
                .expect("non-empty")
                .as_owned_row()
                .clone();
            let boundary_2 = spec
                .last_key(&make_stamped_batch(&[650], 16), &pool)
                .expect("boundary 2")
                .expect("non-empty")
                .as_owned_row()
                .clone();
            let shards = vec![
                KeyRangeShard {
                    lo: None,
                    hi: Some(boundary_1.clone()),
                },
                KeyRangeShard {
                    lo: Some(boundary_1),
                    hi: Some(boundary_2.clone()),
                },
                KeyRangeShard {
                    lo: Some(boundary_2),
                    hi: None,
                },
            ];

            let mut guard = MergeWorkerGuard::with_runtime(cancel.clone(), rt.handle());
            for (ord, shard) in shards.into_iter().enumerate() {
                let handle = spawn_parallel_merge_sealer(ParallelMergeWorkerArgs {
                    params: Arc::clone(&params),
                    partition: partition.clone(),
                    ordinal: u32::try_from(ord).expect("ord fits u32"),
                    schema: Arc::clone(&stamped_schema),
                    spec: spec.clone_for_worker().expect("clone spec"),
                    runs: runs.clone(),
                    shard,
                    worker_cancel: guard.cancel_flag(),
                    parallel_encode: false,
                })
                .expect("spawn merge sealer");
                guard.push(handle);
            }

            // Wait until Sibling 0 has actually finished uploading AND all
            // three siblings have entered `complete()`.
            let mut entered_rx = state.entered.subscribe();
            let mut completed_rx = state.completed.subscribe();
            rt.block_on(async {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    completed_rx.wait_for(|&count| count >= 1),
                )
                .await;
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    entered_rx.wait_for(|&count| count >= 3),
                )
                .await;
            });

            if *state.completed.borrow() < 1 {
                failures.push(format!(
                    "{name}: expected Sibling 0 to finish upload before sibling failure, completed={}",
                    *state.completed.borrow()
                ));
            }
            if *state.entered.borrow() < 3 {
                failures.push(format!(
                    "{name}: expected 3 merge workers in complete(), saw {}",
                    *state.entered.borrow()
                ));
            }
            let finished_key = state
                .completed_keys
                .lock()
                .expect("completed_keys lock")
                .first()
                .cloned();
            if let Some(ref key) = finished_key {
                let head_ok = rt
                    .block_on(base_store.head(&ObjPath::from(key.as_str())))
                    .is_ok();
                if !head_ok {
                    failures.push(format!(
                        "{name}: completed sibling key {key} did not exist in object store before cleanup"
                    ));
                }
            } else {
                failures.push(format!("{name}: no completed sibling key recorded"));
            }
            if pool.reserved() == 0 {
                failures.push(format!(
                    "{name}: pool.reserved() == 0 while merge workers paused"
                ));
            }

            // Trigger Sibling 2 to cancel/fail/panic while Sibling 1 is waiting
            // on cancel and Sibling 0's object is already uploaded.
            if trigger_cancel {
                cancel.cancel();
            } else {
                state.gate.cancel();
            }

            let start = std::time::Instant::now();
            let mut join_err = None;
            while guard.len() > 0 {
                if let Err(err) = guard.join_oldest() {
                    join_err = Some(err);
                    break;
                }
            }
            // Drop the guard so any remaining active sibling workers settle
            // before downstream cleanup runs.
            drop(guard);
            let elapsed = start.elapsed();
            if join_err.is_none() {
                failures.push(format!("{name}: expected merge worker cancel/error/panic"));
            }
            if elapsed >= std::time::Duration::from_millis(1500) {
                failures.push(format!(
                    "{name}: sibling failure took {elapsed:?} to settle Sibling 1 (did not cancel promptly)"
                ));
            }
            if state.active_uploads.load(Ordering::Acquire) != 0 {
                failures.push(format!(
                    "{name}: active_uploads = {} after guard settled",
                    state.active_uploads.load(Ordering::Acquire)
                ));
            }
            let keys = std::mem::take(&mut *uploaded_keys.lock().expect("keys"));
            rt.block_on(cleanup_uncommitted_objects(gated_store, keys));
            if state.cleanup_calls.load(Ordering::Acquire) == 0 {
                failures.push(format!("{name}: expected at least one cleanup call"));
            }
            if state.cleanup_saw_active.load(Ordering::Acquire) != 0 {
                failures.push(format!(
                    "{name}: cleanup saw {} active uploads",
                    state.cleanup_saw_active.load(Ordering::Acquire)
                ));
            }
            if let Some(ref key) = finished_key {
                let saw_finished_key = state
                    .deleted_keys
                    .lock()
                    .expect("deleted_keys lock")
                    .iter()
                    .any(|deleted| deleted == key);
                if !saw_finished_key {
                    failures.push(format!(
                        "{name}: downstream cleanup hook did not observe completed sibling key {key}"
                    ));
                }
                let post_cleanup_head = rt.block_on(base_store.head(&ObjPath::from(key.as_str())));
                if !matches!(post_cleanup_head, Err(object_store::Error::NotFound { .. })) {
                    failures.push(format!(
                        "{name}: completed sibling key {key} still present after cleanup: {post_cleanup_head:?}"
                    ));
                }
            }
            drop(runs);
            if pool.reserved() != 0 {
                failures.push(format!(
                    "{name}: pool.reserved() = {} after cleanup",
                    pool.reserved()
                ));
            }
        }

        assert!(
            failures.is_empty(),
            "r3_bulk_workers_settle_before_cleanup failures:\n{}",
            failures.join("\n")
        );
    }

    /// Reads all `(group_key, payload)` rows from a written Vortex file on
    /// local disk and asserts internal non-decreasing `group_key` order.
    fn read_sorted_vortex_keys_and_payloads(
        warehouse: &str,
        root: &std::path::Path,
        df: &DataFile,
    ) -> Vec<(i64, String)> {
        let rel = relativize_uri(warehouse, df.file_path()).expect("relativize");
        let full_path = root.join(rel);
        let run =
            crate::vortex::SealedRun::open_recovered(&full_path).expect("open written vortex file");
        let mut out = Vec::new();
        for batch in run.into_batches(None, 2048).expect("plan vortex scan") {
            let batch = batch.expect("decode vortex batch");
            let key_idx = batch
                .schema()
                .index_of("group_key")
                .expect("group_key column");
            let pay_idx = batch.schema().index_of("payload").expect("payload column");
            let keys = batch
                .column(key_idx)
                .as_any()
                .downcast_ref::<arrow::array::Int64Array>()
                .expect("Int64Array");
            let payloads = batch
                .column(pay_idx)
                .as_any()
                .downcast_ref::<arrow::array::StringArray>()
                .expect("StringArray");
            for i in 0..batch.num_rows() {
                out.push((keys.value(i), payloads.value(i).to_owned()));
            }
        }
        for w in out.windows(2) {
            assert!(
                w[0].0 <= w[1].0,
                "physical rows inside file {} must be non-decreasing: {} > {}",
                df.file_path(),
                w[0].0,
                w[1].0
            );
        }
        out
    }

    /// Lists every object key currently present in `store`.
    fn list_all_object_keys(
        rt: &tokio::runtime::Runtime,
        store: &Arc<dyn ObjectStore>,
    ) -> HashSet<String> {
        use futures_util::TryStreamExt as _;
        rt.block_on(async {
            store
                .list(None)
                .try_collect::<Vec<_>>()
                .await
                .expect("list object store")
                .into_iter()
                .map(|meta| meta.location.to_string())
                .collect()
        })
    }

    /// A sorted multi-batch stream whose total volume exceeds `max_buffer_bytes`
    /// streams directly into concurrent Vortex writers with **zero** temporary
    /// `/tmp` spill files created, commits globally disjoint sorted Vortex
    /// files stamped with `sort_order_id`, preserves exact rows, and returns
    /// `pool.reserved()` to `0`.
    #[test]
    fn streaming_vortex_sorted_exceeding_max_buffer_creates_zero_spill_files() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build tokio runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn ObjectStore> = Arc::new(
            object_store::local::LocalFileSystem::new_with_prefix(dir.path())
                .expect("local object store"),
        );
        // 96 MiB pool -> `scaled_sort_budgets` yields `max_buffer_bytes = 96 MiB`,
        // leaving headroom for 2 concurrent `RemoteObjectSink`s (24 MiB each)
        // plus in-flight batches while total streamed bytes exceed `max_buffer_bytes`.
        let pool = crate::resources::bounded_memory_pool(96 << 20);
        let (max_buffer_bytes, _) = scaled_sort_budgets(&pool);
        let definition = sorted_test_table_definition();
        let expected_sort_order_id = definition.sort_order_id;
        let warehouse = format!("file://{}", dir.path().display());

        let params = BulkWriterParams {
            tenant: DataTenantId::new_v7(),
            table_fqn: "bifrost.datasets.streaming_sorted".to_owned(),
            table_location: format!("{warehouse}/tables/streaming_sorted"),
            warehouse_prefix: warehouse.clone(),
            definition,
            bulk_op_id: Uuid::now_v7(),
            attribution: Attribution::unresolved(),
            workload: None,
            request_id: RequestId::now_v7(),
            receipt_micros: 1_700_000_000_000_000,
            // Roll multiple Vortex files during streaming.
            roll_target_bytes: 2 << 20,
            max_open_partitions: 8,
            objects: Arc::clone(&store),
            runtime: rt.handle().clone(),
            memory_pool: Arc::clone(&pool),
            uploaded_keys: Arc::new(Mutex::new(Vec::new())),
            cancel: CancellationToken::new(),
            effective_cpu: 4,
        };

        let user_schema = Arc::new(Schema::new(vec![
            Field::new("group_key", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));

        crate::bulk::cluster_sort::reset_spill_files_created_for_test();

        let (tx, rx) = mpsc::channel(2);
        let writer_handle = std::thread::spawn(move || run_bulk_writer(rx, params));

        // Stream 52 batches x 4,096 rows x ~512 bytes ≈ 107+ MiB > `max_buffer_bytes` (96 MiB).
        let batch_count = 52_usize;
        let rows_per_batch = 4_096_usize;
        let pad = "s".repeat(480);
        let mut total_uncompressed = 0_usize;
        for b in 0..batch_count {
            let base = i64::try_from(b * rows_per_batch).expect("fits i64");
            let keys: Vec<i64> = (0..rows_per_batch)
                .map(|r| base + i64::try_from(r).expect("fits i64"))
                .collect();
            let payloads: Vec<String> = keys.iter().map(|k| format!("k{k:08}-{pad}")).collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&user_schema),
                vec![
                    Arc::new(arrow::array::Int64Array::from(keys)),
                    Arc::new(arrow::array::StringArray::from(payloads)),
                ],
            )
            .expect("build sorted batch");
            total_uncompressed = total_uncompressed.saturating_add(batch_buffer_bytes(&batch));
            let reserved = ReservedBatch::try_new(batch, &pool, "test-stream-sorted")
                .expect("reserve sorted batch");
            if tx.blocking_send(reserved).is_err() {
                drop(tx);
                let writer_outcome = writer_handle.join().expect("writer thread joins cleanly");
                panic!("writer exited early while sending batch {b}: {writer_outcome:?}");
            }
        }
        drop(tx);

        assert!(
            total_uncompressed > max_buffer_bytes,
            "test input ({total_uncompressed} bytes) must exceed max_buffer_bytes ({max_buffer_bytes} bytes)"
        );

        let output = writer_handle
            .join()
            .expect("writer thread joins cleanly")
            .expect("streaming sorted bulk write succeeds");

        assert_eq!(
            crate::bulk::cluster_sort::spill_files_created_for_test(),
            0,
            "sorted streaming bulk load must create 0 temporary spill files"
        );
        let expected_rows = u64::try_from(batch_count * rows_per_batch).expect("fits u64");
        assert_eq!(output.rows_loaded, expected_rows);
        assert!(
            output.data_files.len() >= 2,
            "expected multiple rolled Vortex files, got {}",
            output.data_files.len()
        );
        assert_eq!(
            pool.reserved(),
            0,
            "pool.reserved() must return to 0 after streaming sorted completion"
        );

        let mut all_keys = Vec::with_capacity(batch_count * rows_per_batch);
        let mut ranges: Vec<(i64, i64)> = Vec::new();
        for df in &output.data_files {
            assert_eq!(
                df.sort_order_id(),
                Some(expected_sort_order_id),
                "every committed DataFile must be stamped with table sort_order_id"
            );
            let rows = read_sorted_vortex_keys_and_payloads(&warehouse, dir.path(), df);
            assert!(!rows.is_empty());
            ranges.push((rows[0].0, rows.last().expect("non-empty").0));
            all_keys.extend(rows.into_iter().map(|(k, _)| k));
        }

        ranges.sort_by_key(|(lo, _)| *lo);
        for w in ranges.windows(2) {
            assert!(
                w[0].1 < w[1].0,
                "sibling files must be strictly disjoint: {} >= {}",
                w[0].1,
                w[1].0
            );
        }
        all_keys.sort_unstable();
        let expected_keys: Vec<i64> =
            (0..i64::try_from(expected_rows).expect("fits i64")).collect();
        assert_eq!(all_keys, expected_keys);

        let live_keys = list_all_object_keys(&rt, &store);
        let committed_keys: HashSet<String> = output
            .data_files
            .iter()
            .map(|df| relativize_uri(&warehouse, df.file_path()).expect("relativize"))
            .collect();
        assert_eq!(
            live_keys, committed_keys,
            "object store must contain only committed files (0 B dead data)"
        );
    }

    /// A mostly-sorted stream that stages 3 disjoint provisional Vortex files
    /// (`[100..199]`, `[200..299]`, `[300..399]`) followed by a late wraparound
    /// batch (`[250..269]`) overlapping only file 1 reuses unaffected files 0
    /// and 2 untouched (exact same paths), repairs only the overlapping
    /// component into disjoint sorted files, deletes the replaced provisional
    /// objects (`0 B` dead data), preserves exact rows, and leaves
    /// `pool.reserved() == 0`.
    #[test]
    fn mostly_sorted_late_wraparound_reuses_disjoint_files_and_repairs_only_overlap() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build tokio runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn ObjectStore> = Arc::new(
            object_store::local::LocalFileSystem::new_with_prefix(dir.path())
                .expect("local object store"),
        );
        let pool = crate::resources::bounded_memory_pool(64 << 20);
        let definition = sorted_test_table_definition();
        let expected_sort_order_id = definition.sort_order_id;
        let warehouse = format!("file://{}", dir.path().display());
        let uploaded_keys = Arc::new(Mutex::new(Vec::new()));

        let params = BulkWriterParams {
            tenant: DataTenantId::new_v7(),
            table_fqn: "bifrost.datasets.mostly_sorted".to_owned(),
            table_location: format!("{warehouse}/tables/mostly_sorted"),
            warehouse_prefix: warehouse.clone(),
            definition,
            bulk_op_id: Uuid::now_v7(),
            attribution: Attribution::unresolved(),
            workload: None,
            request_id: RequestId::now_v7(),
            receipt_micros: 1_700_000_000_000_000,
            // Tiny roll target so each monotonic range rolls cleanly into its
            // own provisional Vortex file (`00000`, `00001`, `00002`, `00003`).
            roll_target_bytes: 1,
            max_open_partitions: 8,
            objects: Arc::clone(&store),
            runtime: rt.handle().clone(),
            memory_pool: Arc::clone(&pool),
            uploaded_keys: Arc::clone(&uploaded_keys),
            cancel: CancellationToken::new(),
            effective_cpu: 4,
        };

        let user_schema = Arc::new(Schema::new(vec![
            Field::new("group_key", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let make_batch = |keys: &[i64], tag: &str| -> ReservedBatch {
            let payloads: Vec<String> = keys.iter().map(|k| format!("{tag}-{k:04}")).collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&user_schema),
                vec![
                    Arc::new(arrow::array::Int64Array::from(keys.to_vec())),
                    Arc::new(arrow::array::StringArray::from(payloads)),
                ],
            )
            .expect("build batch");
            ReservedBatch::try_new(batch, &pool, "test-mostly-sorted").expect("reserve batch")
        };

        let range0: Vec<i64> = (100..200).collect();
        let range1: Vec<i64> = (200..300).collect();
        let range2: Vec<i64> = (300..400).collect();
        let late_wrap: Vec<i64> = (250..270).collect();

        let (tx, rx) = mpsc::channel(8);
        tx.blocking_send(make_batch(&range0, "r0"))
            .expect("send r0");
        tx.blocking_send(make_batch(&range1, "r1"))
            .expect("send r1");
        tx.blocking_send(make_batch(&range2, "r2"))
            .expect("send r2");
        tx.blocking_send(make_batch(&late_wrap, "late"))
            .expect("send late wraparound");
        drop(tx);

        let output = run_bulk_writer(rx, params).expect("mostly-sorted bulk write succeeds");

        let expected_rows =
            u64::try_from(range0.len() + range1.len() + range2.len() + late_wrap.len())
                .expect("fits u64");
        assert_eq!(output.rows_loaded, expected_rows);
        assert_eq!(
            pool.reserved(),
            0,
            "pool.reserved() must return to 0 after overlap repair"
        );

        let committed_paths: Vec<String> = output
            .data_files
            .iter()
            .map(|df| relativize_uri(&warehouse, df.file_path()).expect("relativize"))
            .collect();

        // Provisional files `00000` (`[100..199]`) and `00002` (`[300..399]`)
        // must be reused untouched; `00001` (`[200..299]`) and `00003`
        // (`[250..269]`) must be replaced and deleted.
        assert!(
            committed_paths.iter().any(|p| p.contains("/00000-")),
            "unaffected file 00000 must be reused untouched; got {committed_paths:?}"
        );
        assert!(
            committed_paths.iter().any(|p| p.contains("/00002-")),
            "unaffected file 00002 must be reused untouched; got {committed_paths:?}"
        );
        assert!(
            !committed_paths.iter().any(|p| p.contains("/00001-")),
            "overlapped provisional file 00001 must be replaced; got {committed_paths:?}"
        );
        assert!(
            !committed_paths.iter().any(|p| p.contains("/00003-")),
            "overlapped provisional file 00003 must be replaced; got {committed_paths:?}"
        );

        // Verify 0 B dead data in object storage: live objects == committed files.
        let live_keys = list_all_object_keys(&rt, &store);
        let committed_set: HashSet<String> = committed_paths.iter().cloned().collect();
        assert_eq!(
            live_keys, committed_set,
            "replaced provisional Vortex objects must be deleted (0 B dead data)"
        );
        let tracked_keys: HashSet<String> = uploaded_keys
            .lock()
            .expect("uploaded_keys lock")
            .iter()
            .cloned()
            .collect();
        assert_eq!(
            tracked_keys, committed_set,
            "uploaded_keys must retain only live final objects"
        );

        // Verify exact rows, physical ordering, SortOrder stamp, and strict
        // sibling disjointness across all committed files.
        let mut actual_rows: Vec<(i64, String)> = Vec::new();
        let mut ranges: Vec<(i64, i64)> = Vec::new();
        for df in &output.data_files {
            assert_eq!(df.sort_order_id(), Some(expected_sort_order_id));
            let rows = read_sorted_vortex_keys_and_payloads(&warehouse, dir.path(), df);
            assert!(!rows.is_empty());
            ranges.push((rows[0].0, rows.last().expect("non-empty").0));
            actual_rows.extend(rows);
        }
        ranges.sort_by_key(|(lo, _)| *lo);
        for w in ranges.windows(2) {
            assert!(
                w[0].1 < w[1].0,
                "repaired sibling files must be strictly disjoint: {} >= {}",
                w[0].1,
                w[1].0
            );
        }

        let mut expected_all: Vec<(i64, String)> = Vec::new();
        expected_all.extend(range0.iter().map(|k| (*k, format!("r0-{k:04}"))));
        expected_all.extend(range1.iter().map(|k| (*k, format!("r1-{k:04}"))));
        expected_all.extend(range2.iter().map(|k| (*k, format!("r2-{k:04}"))));
        expected_all.extend(late_wrap.iter().map(|k| (*k, format!("late-{k:04}"))));
        expected_all.sort();
        actual_rows.sort();
        assert_eq!(actual_rows, expected_all);
    }

    /// Cancelling or injecting an object-store failure during overlap repair
    /// settles all active workers before cleanup, deletes every provisional and
    /// replacement object (`0` objects remaining), and returns
    /// `pool.reserved()` to `0`.
    #[test]
    fn cancel_and_error_during_streaming_or_overlap_repair_cleans_up_after_settlement() {
        use std::fmt;
        use std::ops::Range;
        use std::sync::atomic::AtomicUsize;

        use async_trait::async_trait;
        use bytes::Bytes;
        use futures_util::stream::BoxStream;
        use object_store::{
            CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta,
            ObjectStore, PutMultipartOptions, PutOptions, PutPayload, PutResult, UploadPart,
            path::Path as ObjPath,
        };

        /// Fault mode injected when a specific ordinal starts uploading.
        #[derive(Clone, Copy)]
        enum FaultMode {
            /// Cancel the request token once the target ordinal opens.
            Cancel,
            /// Fail the target ordinal's multipart upload with an error.
            Fail,
        }

        /// Object store wrapper injecting a fault on a target ordinal while
        /// tracking active multipart uploads to assert settlement before cleanup.
        struct RepairFaultStore {
            /// Inner local filesystem store.
            inner: Arc<dyn ObjectStore>,
            /// Ordinal substring triggering the fault.
            fault_needle: String,
            /// Fault behavior when `fault_needle` matches.
            mode: FaultMode,
            /// Shared request cancellation token.
            cancel: CancellationToken,
            /// Number of currently open multipart uploads.
            active_uploads: Arc<AtomicUsize>,
        }

        impl fmt::Debug for RepairFaultStore {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct("RepairFaultStore").finish()
            }
        }

        impl fmt::Display for RepairFaultStore {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("RepairFaultStore")
            }
        }

        /// Multipart upload wrapper decrementing `active_uploads` on drop.
        struct TrackedUpload {
            /// Inner multipart upload handle.
            inner: Box<dyn MultipartUpload>,
            /// Active upload counter decremented on drop.
            active_uploads: Arc<AtomicUsize>,
        }

        impl fmt::Debug for TrackedUpload {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct("TrackedUpload").finish()
            }
        }

        impl Drop for TrackedUpload {
            fn drop(&mut self) {
                self.active_uploads.fetch_sub(1, Ordering::AcqRel);
            }
        }

        #[async_trait]
        impl MultipartUpload for TrackedUpload {
            fn put_part(&mut self, data: PutPayload) -> UploadPart {
                self.inner.put_part(data)
            }

            async fn complete(&mut self) -> object_store::Result<PutResult> {
                self.inner.complete().await
            }

            async fn abort(&mut self) -> object_store::Result<()> {
                self.inner.abort().await
            }
        }

        #[async_trait]
        impl ObjectStore for RepairFaultStore {
            async fn put_opts(
                &self,
                location: &ObjPath,
                payload: PutPayload,
                opts: PutOptions,
            ) -> object_store::Result<PutResult> {
                self.inner.put_opts(location, payload, opts).await
            }

            async fn put_multipart_opts(
                &self,
                location: &ObjPath,
                opts: PutMultipartOptions,
            ) -> object_store::Result<Box<dyn MultipartUpload>> {
                if location.as_ref().contains(&self.fault_needle) {
                    match self.mode {
                        FaultMode::Cancel => {
                            self.cancel.cancel();
                        }
                        FaultMode::Fail => {
                            return Err(object_store::Error::Generic {
                                store: "repair-fault",
                                source: "injected repair upload failure".into(),
                            });
                        }
                    }
                }
                let inner = self.inner.put_multipart_opts(location, opts).await?;
                self.active_uploads.fetch_add(1, Ordering::AcqRel);
                Ok(Box::new(TrackedUpload {
                    inner,
                    active_uploads: Arc::clone(&self.active_uploads),
                }))
            }

            async fn get_opts(
                &self,
                location: &ObjPath,
                options: GetOptions,
            ) -> object_store::Result<GetResult> {
                self.inner.get_opts(location, options).await
            }

            fn delete_stream(
                &self,
                locations: BoxStream<'static, object_store::Result<ObjPath>>,
            ) -> BoxStream<'static, object_store::Result<ObjPath>> {
                assert_eq!(
                    self.active_uploads.load(Ordering::Acquire),
                    0,
                    "all workers must settle before object cleanup runs"
                );
                self.inner.delete_stream(locations)
            }

            fn list(
                &self,
                prefix: Option<&ObjPath>,
            ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
                self.inner.list(prefix)
            }

            async fn list_with_delimiter(
                &self,
                prefix: Option<&ObjPath>,
            ) -> object_store::Result<ListResult> {
                self.inner.list_with_delimiter(prefix).await
            }

            async fn copy_opts(
                &self,
                from: &ObjPath,
                to: &ObjPath,
                options: CopyOptions,
            ) -> object_store::Result<()> {
                self.inner.copy_opts(from, to, options).await
            }

            async fn get_ranges(
                &self,
                location: &ObjPath,
                ranges: &[Range<u64>],
            ) -> object_store::Result<Vec<Bytes>> {
                self.inner.get_ranges(location, ranges).await
            }
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build tokio runtime");
        let definition = sorted_test_table_definition();
        let user_schema = Arc::new(Schema::new(vec![
            Field::new("group_key", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));

        // Case 1: Fail during streaming on ordinal 00001 after 00000 staged.
        // Case 2: Cancel during overlap repair when replacement ordinal 00003 opens.
        // Case 3: Fail during overlap repair when replacement ordinal 00003 opens.
        for (label, needle, mode) in [
            ("streaming-error", "/00001-", FaultMode::Fail),
            ("repair-cancel", "/00003-", FaultMode::Cancel),
            ("repair-error", "/00003-", FaultMode::Fail),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let base_store: Arc<dyn ObjectStore> = Arc::new(
                object_store::local::LocalFileSystem::new_with_prefix(dir.path())
                    .expect("local store"),
            );
            let cancel = CancellationToken::new();
            let active_uploads = Arc::new(AtomicUsize::new(0));
            let fault_store: Arc<dyn ObjectStore> = Arc::new(RepairFaultStore {
                inner: Arc::clone(&base_store),
                fault_needle: needle.to_owned(),
                mode,
                cancel: cancel.clone(),
                active_uploads: Arc::clone(&active_uploads),
            });
            let pool = crate::resources::bounded_memory_pool(64 << 20);
            let uploaded_keys = Arc::new(Mutex::new(Vec::new()));
            let warehouse = format!("file://{}", dir.path().display());

            let params = BulkWriterParams {
                tenant: DataTenantId::new_v7(),
                table_fqn: format!("bifrost.datasets.{label}"),
                table_location: format!("{warehouse}/tables/{label}"),
                warehouse_prefix: warehouse,
                definition: Arc::clone(&definition),
                bulk_op_id: Uuid::now_v7(),
                attribution: Attribution::unresolved(),
                workload: None,
                request_id: RequestId::now_v7(),
                receipt_micros: 1_700_000_000_000_000,
                roll_target_bytes: 1,
                max_open_partitions: 8,
                objects: Arc::clone(&fault_store),
                runtime: rt.handle().clone(),
                memory_pool: Arc::clone(&pool),
                uploaded_keys: Arc::clone(&uploaded_keys),
                cancel,
                effective_cpu: 4,
            };

            let make_batch = |keys: &[i64]| -> ReservedBatch {
                let payloads: Vec<String> = keys.iter().map(|k| format!("v-{k:04}")).collect();
                let batch = RecordBatch::try_new(
                    Arc::clone(&user_schema),
                    vec![
                        Arc::new(arrow::array::Int64Array::from(keys.to_vec())),
                        Arc::new(arrow::array::StringArray::from(payloads)),
                    ],
                )
                .expect("build batch");
                ReservedBatch::try_new(batch, &pool, "test-fault").expect("reserve")
            };

            let (tx, rx) = mpsc::channel(8);
            // Stages 00000 (`[100..199]`), 00001 (`[200..299]`), 00002 (`[150..169]`
            // overlapping 00000) -> overlap repair opens replacement ordinal 00003.
            tx.blocking_send(make_batch(&(100..200).collect::<Vec<_>>()))
                .expect("send b0");
            tx.blocking_send(make_batch(&(200..300).collect::<Vec<_>>()))
                .expect("send b1");
            tx.blocking_send(make_batch(&(150..170).collect::<Vec<_>>()))
                .expect("send b2");
            drop(tx);

            let err =
                run_bulk_writer(rx, params).expect_err(&format!("{label}: expected error/cancel"));
            if matches!(mode, FaultMode::Cancel) {
                assert!(
                    matches!(err, BulkIngestError::ShuttingDown),
                    "{label}: expected ShuttingDown, got {err:?}"
                );
            }
            assert_eq!(
                active_uploads.load(Ordering::Acquire),
                0,
                "{label}: all active uploads must settle before writer returns"
            );

            let keys = std::mem::take(&mut *uploaded_keys.lock().expect("keys"));
            assert!(
                !keys.is_empty(),
                "{label}: expected tracked provisional/replacement keys for cleanup"
            );
            rt.block_on(cleanup_uncommitted_objects(Arc::clone(&fault_store), keys));

            let remaining = list_all_object_keys(&rt, &base_store);
            assert!(
                remaining.is_empty(),
                "{label}: all provisional and replacement objects must be deleted, found {remaining:?}"
            );
            assert_eq!(
                pool.reserved(),
                0,
                "{label}: pool.reserved() must return to 0 after error/cancel cleanup"
            );
        }
    }

    /// When cloning `pending_roll_boundary` fails after spawning a sorted
    /// sealer, the spawned worker remains registered in `active_sealer` and is
    /// cancelled and joined on drop rather than detaching to race cleanup.
    #[test]
    fn open_sorted_sealer_key_clone_failure_retains_handle_for_settlement() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn ObjectStore> = Arc::new(
            object_store::local::LocalFileSystem::new_with_prefix(dir.path()).expect("local store"),
        );
        let definition = sorted_test_table_definition();
        let user_schema = Arc::new(Schema::new(vec![
            Field::new("group_key", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let pool = crate::resources::bounded_memory_pool(64 << 20);
        let warehouse = format!("file://{}", dir.path().display());

        let params = BulkWriterParams {
            tenant: DataTenantId::new_v7(),
            table_fqn: "bifrost.datasets.sealer_settle_test".to_owned(),
            table_location: format!("{warehouse}/tables/sealer_settle_test"),
            warehouse_prefix: warehouse,
            definition: Arc::clone(&definition),
            bulk_op_id: Uuid::now_v7(),
            attribution: Attribution::unresolved(),
            workload: None,
            request_id: RequestId::now_v7(),
            receipt_micros: 1_700_000_000_000_000,
            roll_target_bytes: 1,
            max_open_partitions: 8,
            objects: Arc::clone(&store),
            runtime: rt.handle().clone(),
            memory_pool: Arc::clone(&pool),
            uploaded_keys: Arc::new(Mutex::new(Vec::new())),
            cancel: CancellationToken::new(),
            effective_cpu: 2,
        };

        let mut writer = BulkWriterState::new(params);
        let partition = PhysicalPartition::time_only(
            crate::catalog::TimePartition::from_iceberg_transform_value(
                crate::catalog::TimeGranularity::Day,
                19_675,
            )
            .expect("day partition"),
        );
        let spec = SortKeySpec::try_new(
            "bifrost.datasets.sealer_settle_test",
            &user_schema,
            definition.layout.sort_keys(),
        )
        .expect("sort spec");
        writer.sorted_partitions.insert(
            partition.clone(),
            SortedPartitionState {
                spec: spec.clone_for_worker().expect("clone spec"),
                schema: Arc::clone(&user_schema),
                active_sealer: None,
                staged_files: Vec::new(),
                sort_buffer: None,
                tiny_wraparound_count: 0,
                unsorted_batch_count: 0,
                force_sort_buffer: false,
            },
        );

        let long_payload = "x".repeat(4096);
        let batch = RecordBatch::try_new(
            Arc::clone(&user_schema),
            vec![
                Arc::new(arrow::array::Int64Array::from(vec![1_i64, 2_i64])),
                Arc::new(arrow::array::StringArray::from(vec![
                    long_payload.as_str(),
                    long_payload.as_str(),
                ])),
            ],
        )
        .expect("build batch");
        let slice = ReservedBatch::try_new(batch, &pool, "test-slice").expect("reserve slice");
        let (min_key, max_key) = match spec
            .inspect_batch_order_reserved(&slice.batch, &pool)
            .expect("inspect order")
            .expect("non-empty batch")
        {
            BatchOrder::Monotonic {
                first_key,
                last_key,
            } => (first_key, last_key),
            BatchOrder::SingleWraparound { .. } | BatchOrder::Unsorted => {
                panic!("expected monotonic batch")
            }
        };

        // Measure the exact reservation taken by `RemoteObjectSink::open_with_pool`
        // so we leave enough room for `spawn_streaming_sealer` to open and start
        // its background worker while forcing `max_key.try_clone` to fail with
        // `CapacityExceeded`.
        let before_probe = pool.reserved();
        let probe_sink = RemoteObjectSink::open_with_pool(
            Arc::clone(&store),
            rt.handle().clone(),
            "probe-sink-reservation",
            &pool,
        )
        .expect("open probe sink");
        let sink_bytes = pool.reserved().saturating_sub(before_probe);
        drop(probe_sink);

        let remaining = (64_usize << 20)
            .saturating_sub(pool.reserved())
            .saturating_sub(sink_bytes);
        let exhaust = reserve_pool_bytes(&pool, "test-exhaust", remaining).expect("exhaust pool");

        let err = writer
            .open_sorted_sealer_with_batch(&partition, slice, min_key, max_key)
            .expect_err("rollover key clone must fail on exhausted pool");
        assert!(
            matches!(err, BulkIngestError::CapacityExceeded { .. }),
            "expected CapacityExceeded, got {err:?}"
        );
        assert!(
            writer
                .sorted_partitions
                .get(&partition)
                .expect("partition state")
                .active_sealer
                .is_some(),
            "spawned sealer handle must stay registered in active_sealer for drop-time settlement"
        );

        drop(exhaust);
        drop(writer);
        assert_eq!(
            pool.reserved(),
            0,
            "all reservations must release to 0 after writer drop settles the worker"
        );
    }

    /// Overlap repair pre-reserves the trustworthy `max_chunk_decoded_bytes`
    /// decode+cast bound before decoding any Vortex chunk, refusing with
    /// `CapacityExceeded` on a constrained pool even when the compressed
    /// Vortex file size is tiny.
    #[test]
    fn vortex_overlap_repair_refuses_pre_decode_on_constrained_pool() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn ObjectStore> = Arc::new(
            object_store::local::LocalFileSystem::new_with_prefix(dir.path()).expect("local store"),
        );
        let definition = sorted_test_table_definition();
        let user_schema = Arc::new(Schema::new(vec![
            Field::new("group_key", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let stage_pool = crate::resources::bounded_memory_pool(64 << 20);
        let uploaded_keys = Arc::new(Mutex::new(Vec::new()));
        let warehouse = format!("file://{}", dir.path().display());

        let params = BulkWriterParams {
            tenant: DataTenantId::new_v7(),
            table_fqn: "bifrost.datasets.vortex_pre_decode_bound".to_owned(),
            table_location: format!("{warehouse}/tables/vortex_pre_decode_bound"),
            warehouse_prefix: warehouse,
            definition: Arc::clone(&definition),
            bulk_op_id: Uuid::now_v7(),
            attribution: Attribution::unresolved(),
            workload: None,
            request_id: RequestId::now_v7(),
            receipt_micros: 1_700_000_000_000_000,
            roll_target_bytes: 1,
            max_open_partitions: 8,
            objects: Arc::clone(&store),
            runtime: rt.handle().clone(),
            memory_pool: Arc::clone(&stage_pool),
            uploaded_keys: Arc::clone(&uploaded_keys),
            cancel: CancellationToken::new(),
            effective_cpu: 2,
        };

        // Stage two overlapping provisional Vortex files with highly
        // compressible repeated 1 KiB strings (~1 MiB uncompressed each,
        // tiny compressed Vortex file size).
        let mut writer = BulkWriterState::new(params);
        let repeated = "A".repeat(1024);
        for range in [0_i64..1024, 512_i64..1536] {
            let keys: Vec<i64> = range.collect();
            let payloads: Vec<&str> = vec![repeated.as_str(); keys.len()];
            let batch = RecordBatch::try_new(
                Arc::clone(&user_schema),
                vec![
                    Arc::new(arrow::array::Int64Array::from(keys)),
                    Arc::new(arrow::array::StringArray::from(payloads)),
                ],
            )
            .expect("build compressible batch");
            let reserved =
                ReservedBatch::try_new(batch, &stage_pool, "stage-batch").expect("reserve batch");
            writer.write_batch(reserved).expect("stage monotonic batch");
        }

        let partition = writer
            .sorted_partitions
            .keys()
            .next()
            .expect("sorted partition present")
            .clone();
        writer
            .retire_sorted_sealer(&partition)
            .expect("retire active sealer");
        writer
            .drain_staged_sealing_handles(0)
            .expect("drain staged sealers");

        let state = writer
            .sorted_partitions
            .remove(&partition)
            .expect("sorted partition state");
        assert_eq!(state.staged_files.len(), 2);
        let max_file_size = state
            .staged_files
            .iter()
            .map(|f| f.file_size)
            .max()
            .expect("staged files non-empty");
        let min_decoded_bound = state
            .staged_files
            .iter()
            .map(|f| f.max_chunk_decoded_bytes)
            .min()
            .expect("staged files non-empty");
        assert!(
            min_decoded_bound > usize::try_from(max_file_size).unwrap_or(0) * 8,
            "expected highly compressible file (file_size={max_file_size}, max_chunk_decoded_bytes={min_decoded_bound})"
        );

        // Constrain the repair memory pool so `file_size * 4` + reader init
        // would have fit, while the real `max_chunk_decoded_bytes * 2`
        // pre-decode workspace reservation must refuse before decoding.
        let tight_pool_limit = min_decoded_bound + (512 << 10);
        let tight_pool = crate::resources::bounded_memory_pool(tight_pool_limit);
        let inputs: Vec<OverlapMergeInput> = state
            .staged_files
            .into_iter()
            .map(|staged| {
                OverlapMergeInput::Vortex(VortexMergeInput {
                    objects: Arc::clone(&store),
                    runtime: rt.handle().clone(),
                    object_key: staged.object_key,
                    file_size: staged.file_size,
                    min_key: staged.min_key,
                    max_key: staged.max_key,
                    max_chunk_decoded_bytes: staged.max_chunk_decoded_bytes,
                })
            })
            .collect();

        let err = merge_overlap_inputs(
            inputs,
            &state.spec,
            &state.schema,
            &tight_pool,
            // Pass a generous residency ceiling so `VortexRunCursor::advance`
            // itself exercises the pre-decode reservation check.
            tight_pool_limit * 16,
            &AtomicBool::new(false),
            |_| Ok(()),
        )
        .expect_err("pre-decode reservation must refuse on constrained pool");
        assert!(
            matches!(err, BulkIngestError::CapacityExceeded { .. }),
            "expected CapacityExceeded, got {err:?}"
        );
        assert_eq!(
            tight_pool.reserved(),
            0,
            "tight pool reservations must unwind cleanly on refusal"
        );
    }

    /// When deleting a replaced provisional Vortex object fails after overlap
    /// repair, `repair_overlapping_component` fails the bulk load and retains
    /// the unconfirmed object key in `uploaded_keys` so abort cleanup can retry
    /// deletion rather than publishing with dead provisional objects left over.
    #[test]
    fn repair_overlapping_component_delete_failure_fails_load_and_preserves_key_for_cleanup() {
        use std::fmt;
        use std::ops::Range;

        use async_trait::async_trait;
        use bytes::Bytes;
        use futures_util::stream::BoxStream;
        use object_store::{
            CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta,
            ObjectStore, PutMultipartOptions, PutOptions, PutPayload, PutResult,
            path::Path as ObjPath,
        };

        /// Object store wrapper that injects a deletion error for any key
        /// containing `fail_delete_needle`.
        struct FailDeleteStore {
            /// Inner local filesystem store.
            inner: Arc<dyn ObjectStore>,
            /// Key substring whose `delete` calls fail.
            fail_delete_needle: String,
        }

        impl fmt::Debug for FailDeleteStore {
            /// Formats `FailDeleteStore` for debugging output.
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct("FailDeleteStore").finish()
            }
        }

        impl fmt::Display for FailDeleteStore {
            /// Formats the human-readable store label.
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("FailDeleteStore")
            }
        }

        #[async_trait]
        impl ObjectStore for FailDeleteStore {
            /// Delegates `put_opts` to the inner store.
            ///
            /// # Errors
            ///
            /// Propagates any error returned by the inner store.
            async fn put_opts(
                &self,
                location: &ObjPath,
                payload: PutPayload,
                opts: PutOptions,
            ) -> object_store::Result<PutResult> {
                self.inner.put_opts(location, payload, opts).await
            }

            /// Delegates `put_multipart_opts` to the inner store.
            ///
            /// # Errors
            ///
            /// Propagates any error returned by the inner store.
            async fn put_multipart_opts(
                &self,
                location: &ObjPath,
                opts: PutMultipartOptions,
            ) -> object_store::Result<Box<dyn MultipartUpload>> {
                self.inner.put_multipart_opts(location, opts).await
            }

            /// Delegates `get_opts` to the inner store.
            ///
            /// # Errors
            ///
            /// Propagates any error returned by the inner store.
            async fn get_opts(
                &self,
                location: &ObjPath,
                options: GetOptions,
            ) -> object_store::Result<GetResult> {
                self.inner.get_opts(location, options).await
            }

            /// Delegates `get_ranges` to the inner store.
            ///
            /// # Errors
            ///
            /// Propagates any error returned by the inner store.
            async fn get_ranges(
                &self,
                location: &ObjPath,
                ranges: &[Range<u64>],
            ) -> object_store::Result<Vec<Bytes>> {
                self.inner.get_ranges(location, ranges).await
            }

            /// Deletes each streamed path from the inner store, injecting a
            /// generic error for any path containing `fail_delete_needle`.
            fn delete_stream(
                &self,
                locations: BoxStream<'static, object_store::Result<ObjPath>>,
            ) -> BoxStream<'static, object_store::Result<ObjPath>> {
                use futures_util::StreamExt as _;
                let inner = Arc::clone(&self.inner);
                let needle = self.fail_delete_needle.clone();
                locations
                    .then(move |loc| {
                        let inner = Arc::clone(&inner);
                        let needle = needle.clone();
                        async move {
                            let path = loc?;
                            if path.as_ref().contains(&needle) {
                                return Err(object_store::Error::Generic {
                                    store: "fail-delete",
                                    source: "injected provisional delete failure".into(),
                                });
                            }
                            inner.delete(&path).await?;
                            Ok(path)
                        }
                    })
                    .boxed()
            }

            /// Delegates `list` to the inner store.
            fn list(
                &self,
                prefix: Option<&ObjPath>,
            ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
                self.inner.list(prefix)
            }

            /// Delegates `list_with_delimiter` to the inner store.
            ///
            /// # Errors
            ///
            /// Propagates any error returned by the inner store.
            async fn list_with_delimiter(
                &self,
                prefix: Option<&ObjPath>,
            ) -> object_store::Result<ListResult> {
                self.inner.list_with_delimiter(prefix).await
            }

            /// Delegates `copy_opts` to the inner store.
            ///
            /// # Errors
            ///
            /// Propagates any error returned by the inner store.
            async fn copy_opts(
                &self,
                from: &ObjPath,
                to: &ObjPath,
                options: CopyOptions,
            ) -> object_store::Result<()> {
                self.inner.copy_opts(from, to, options).await
            }
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let base_store: Arc<dyn ObjectStore> = Arc::new(
            object_store::local::LocalFileSystem::new_with_prefix(dir.path()).expect("local store"),
        );
        let fault_store: Arc<dyn ObjectStore> = Arc::new(FailDeleteStore {
            inner: Arc::clone(&base_store),
            fail_delete_needle: "/00000-".to_owned(),
        });
        let definition = sorted_test_table_definition();
        let user_schema = Arc::new(Schema::new(vec![
            Field::new("group_key", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let pool = crate::resources::bounded_memory_pool(64 << 20);
        let uploaded_keys = Arc::new(Mutex::new(Vec::new()));
        let warehouse = format!("file://{}", dir.path().display());

        let params = BulkWriterParams {
            tenant: DataTenantId::new_v7(),
            table_fqn: "bifrost.datasets.repair_delete_fail".to_owned(),
            table_location: format!("{warehouse}/tables/repair_delete_fail"),
            warehouse_prefix: warehouse,
            definition: Arc::clone(&definition),
            bulk_op_id: Uuid::now_v7(),
            attribution: Attribution::unresolved(),
            workload: None,
            request_id: RequestId::now_v7(),
            receipt_micros: 1_700_000_000_000_000,
            roll_target_bytes: 1,
            max_open_partitions: 8,
            objects: Arc::clone(&fault_store),
            runtime: rt.handle().clone(),
            memory_pool: Arc::clone(&pool),
            uploaded_keys: Arc::clone(&uploaded_keys),
            cancel: CancellationToken::new(),
            effective_cpu: 2,
        };

        let make_batch = |keys: &[i64]| -> ReservedBatch {
            let payloads: Vec<String> = keys.iter().map(|k| format!("v-{k:04}")).collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&user_schema),
                vec![
                    Arc::new(arrow::array::Int64Array::from(keys.to_vec())),
                    Arc::new(arrow::array::StringArray::from(payloads)),
                ],
            )
            .expect("build batch");
            ReservedBatch::try_new(batch, &pool, "test-delete-fail").expect("reserve")
        };

        let (tx, rx) = mpsc::channel(8);
        // Overlapping provisional files: 00000 (`[100..200)`) and 00001 (`[150..250)`).
        tx.blocking_send(make_batch(&(100..200).collect::<Vec<_>>()))
            .expect("send b0");
        tx.blocking_send(make_batch(&(150..250).collect::<Vec<_>>()))
            .expect("send b1");
        drop(tx);

        let err = run_bulk_writer(rx, params)
            .expect_err("provisional delete failure must fail bulk load");
        assert!(
            matches!(err, BulkIngestError::Internal { ref detail } if detail.contains("failed to delete replaced provisional Vortex object")),
            "expected provisional delete Internal error, got {err:?}"
        );

        let retained_keys = uploaded_keys.lock().expect("uploaded keys").clone();
        assert!(
            retained_keys.iter().any(|k| k.contains("/00000-")),
            "unconfirmed provisional key /00000- must stay in uploaded_keys for cleanup, got {retained_keys:?}"
        );
        assert!(
            !retained_keys.iter().any(|k| k.contains("/00001-")),
            "confirmed-deleted provisional key /00001- should be removed from uploaded_keys, got {retained_keys:?}"
        );

        // Retry cleanup against the underlying healthy store and confirm 0 objects remain.
        rt.block_on(cleanup_uncommitted_objects(
            Arc::clone(&base_store),
            retained_keys,
        ));
        let remaining = list_all_object_keys(&rt, &base_store);
        assert!(
            remaining.is_empty(),
            "abort cleanup must remove all retained provisional and replacement objects, found {remaining:?}"
        );
        assert_eq!(pool.reserved(), 0);
    }

    /// Overlap repair accounts for nested `FixedSizeBinary(1)` -> `Binary`
    /// storage-schema offset expansion inside `List<FixedSizeBinary(1)>`, so
    /// `VortexRunCursor::open` pre-reserves the expanded storage+cast bound
    /// and refuses on a constrained pool before Vortex decode/cast allocates.
    #[test]
    fn vortex_overlap_repair_nested_fixed_size_binary_refuses_pre_decode_on_constrained_pool() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn ObjectStore> = Arc::new(
            object_store::local::LocalFileSystem::new_with_prefix(dir.path()).expect("local store"),
        );

        let wire = PhysicalLayoutWire {
            time_column: None,
            partition_by: vec![PartitionFieldWire {
                column: WYRD_INGESTED_AT.to_owned(),
                transform: PartitionTransformWire::Day,
                buckets: None,
                width: None,
            }],
            sort_keys: vec![SortKeyWire {
                column: "group_key".to_owned(),
                direction: SortDirectionWire::Asc,
                null_order: NullOrderWire::Last,
            }],
            bloom_columns: Vec::new(),
        };
        let element_field = Arc::new(Field::new("element", DataType::FixedSizeBinary(1), false));
        let payload_field =
            Field::new("payload", DataType::List(Arc::clone(&element_field)), false);
        let iceberg_schema = Arc::new(
            crate::tables::iceberg_schema_for(&Schema::new(
                crate::tables::managed_columns::ensure_managed_columns(vec![
                    Field::new("group_key", DataType::Int64, false),
                    payload_field.clone(),
                ]),
            ))
            .expect("build iceberg schema"),
        );
        let arrow_schema =
            iceberg::arrow::schema_to_arrow_schema(&iceberg_schema).expect("arrow schema");
        let layout = PhysicalLayout::resolve(
            "bifrost.datasets.nested_fsb_pre_decode",
            &arrow_schema,
            Some(&wire),
        )
        .expect("resolve layout");
        let partition_scheme = PartitionScheme::of_wire(&wire, 0).expect("partition scheme");
        let definition = Arc::new(TableDefinition {
            table_version: TableVersion::INITIAL,
            spec_id: 0,
            sort_order_id: 1,
            schema: iceberg_schema,
            layout,
            partition_scheme,
        });
        let user_schema = Arc::new(Schema::new(vec![
            Field::new("group_key", DataType::Int64, false),
            payload_field,
        ]));

        let stage_pool = crate::resources::bounded_memory_pool(64 << 20);
        let uploaded_keys = Arc::new(Mutex::new(Vec::new()));
        let warehouse = format!("file://{}", dir.path().display());

        let params = BulkWriterParams {
            tenant: DataTenantId::new_v7(),
            table_fqn: "bifrost.datasets.nested_fsb_pre_decode".to_owned(),
            table_location: format!("{warehouse}/tables/nested_fsb_pre_decode"),
            warehouse_prefix: warehouse,
            definition,
            bulk_op_id: Uuid::now_v7(),
            attribution: Attribution::unresolved(),
            workload: None,
            request_id: RequestId::now_v7(),
            receipt_micros: 1_700_000_000_000_000,
            roll_target_bytes: 1,
            max_open_partitions: 8,
            objects: Arc::clone(&store),
            runtime: rt.handle().clone(),
            memory_pool: Arc::clone(&stage_pool),
            uploaded_keys: Arc::clone(&uploaded_keys),
            cancel: CancellationToken::new(),
            effective_cpu: 2,
        };

        // 16 rows x 32,768 1-byte FixedSizeBinary items = 512 KiB logical
        // payload per batch, but storage_schema widens the child to Binary,
        // adding (524,288 + 1) * 4 = ~2 MiB of i32 offsets (~5x logical).
        let items_per_row = 32_768_usize;
        let rows_per_batch = 16_usize;
        let child_count = rows_per_batch * items_per_row;
        let expected_offset_expansion = (child_count + 1) * std::mem::size_of::<i32>();

        let mut writer = BulkWriterState::new(params);
        let mut logical_batch_bytes = 0_usize;
        for range in [0_i64..16, 8_i64..24] {
            let keys: Vec<i64> = range.collect();
            let values = arrow::array::FixedSizeBinaryArray::try_from_sparse_iter_with_size(
                std::iter::repeat_n(Some([0xAB_u8]), child_count),
                1,
            )
            .expect("build FixedSizeBinary(1) child array");
            let offsets: Vec<i32> = (0..=keys.len())
                .map(|idx| i32::try_from(idx * items_per_row).expect("offset fits i32"))
                .collect();
            let list = arrow::array::ListArray::new(
                Arc::clone(&element_field),
                arrow::buffer::OffsetBuffer::new(offsets.into()),
                Arc::new(values),
                None,
            );
            let batch = RecordBatch::try_new(
                Arc::clone(&user_schema),
                vec![
                    Arc::new(arrow::array::Int64Array::from(keys)),
                    Arc::new(list),
                ],
            )
            .expect("build nested List<FixedSizeBinary(1)> batch");
            logical_batch_bytes = logical_batch_bytes
                .max(batch_buffer_bytes(&batch).max(batch.get_array_memory_size()));
            let reserved =
                ReservedBatch::try_new(batch, &stage_pool, "stage-nested-fsb").expect("reserve");
            writer.write_batch(reserved).expect("stage nested batch");
        }

        let partition = writer
            .sorted_partitions
            .keys()
            .next()
            .expect("sorted partition present")
            .clone();
        writer
            .retire_sorted_sealer(&partition)
            .expect("retire active sealer");
        writer
            .drain_staged_sealing_handles(0)
            .expect("drain staged sealers");

        let state = writer
            .sorted_partitions
            .remove(&partition)
            .expect("sorted partition state");
        assert_eq!(state.staged_files.len(), 2);
        let min_decoded_bound = state
            .staged_files
            .iter()
            .map(|f| f.max_chunk_decoded_bytes)
            .min()
            .expect("staged files non-empty");
        assert!(
            min_decoded_bound >= logical_batch_bytes + expected_offset_expansion,
            "max_chunk_decoded_bytes ({min_decoded_bound}) must include nested FixedSizeBinary->Binary offset expansion ({expected_offset_expansion}) above logical bytes ({logical_batch_bytes})"
        );

        // Choose a pool limit that is strictly larger than the old 3x logical
        // bound + top-level offset headroom (~1.7 MiB), yet smaller than the
        // true 3x storage-expanded decode+cast workspace (~7.5 MiB), proving
        // pre-decode refusal before Vortex decode/cast allocates.
        let tight_pool_limit = logical_batch_bytes * 4;
        assert!(
            tight_pool_limit < min_decoded_bound * 3,
            "tight_pool_limit ({tight_pool_limit}) must sit below 3x storage-expanded bound ({})",
            min_decoded_bound * 3
        );
        let tight_pool = crate::resources::bounded_memory_pool(tight_pool_limit);
        let inputs: Vec<OverlapMergeInput> = state
            .staged_files
            .into_iter()
            .map(|staged| {
                OverlapMergeInput::Vortex(VortexMergeInput {
                    objects: Arc::clone(&store),
                    runtime: rt.handle().clone(),
                    object_key: staged.object_key,
                    file_size: staged.file_size,
                    min_key: staged.min_key,
                    max_key: staged.max_key,
                    max_chunk_decoded_bytes: staged.max_chunk_decoded_bytes,
                })
            })
            .collect();

        let err = merge_overlap_inputs(
            inputs,
            &state.spec,
            &state.schema,
            &tight_pool,
            tight_pool_limit * 16,
            &AtomicBool::new(false),
            |_| Ok(()),
        )
        .expect_err(
            "nested FixedSizeBinary pre-decode reservation must refuse on constrained pool",
        );
        assert!(
            matches!(err, BulkIngestError::CapacityExceeded { .. }),
            "expected CapacityExceeded, got {err:?}"
        );
        assert_eq!(
            tight_pool.reserved(),
            0,
            "tight pool reservations must unwind cleanly on refusal"
        );
    }
}
