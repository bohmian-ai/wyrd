//! Synchronous `spawn_blocking` Vortex writer pipeline for Bifrost bulk load.
//!
//! Consumes memory-reserved batches from the bounded IPC channel, enforces
//! caller-column / managed-column rules, conforms to the pinned table
//! definition's Iceberg schema, stamps all `MANAGED_COLUMNS` with one
//! `PostgreSQL`-anchored `wyrd_ingested_at` instant, splits rows by
//! [`PhysicalPartition`], and produces independently sorted immutable Vortex
//! parts directly in object storage (zero `/tmp` spill, one Vortex encode pass):
//! - **Unsorted tables:** stream directly into per-partition background
//!   `StreamingSealer` workers, rolling at `roll_target_bytes`.
//! - **Sorted tables (`sort_keys` declared):** verify full cluster-key order on
//!   every incoming batch via `SortKeySpec::inspect_batch_order_reserved`.
//!   Monotonic batches stream directly into `StreamingSealer` workers (rolling
//!   into balanced parts at `sorted_part_roll_target_bytes` and cleanly
//!   rolling on cross-batch wraparounds); `BatchOrder::SingleWraparound`
//!   batches split zero-copy into monotonic head + tail across part boundaries
//!   when a streaming sealer is already open for the partition (and otherwise
//!   route through the in-memory unsorted buffer to avoid emitting tiny stub
//!   files); genuinely `BatchOrder::Unsorted` batches buffer up to a
//!   `MemoryPool`-scaled chunk budget and sort in memory on concurrent
//!   `effective_cpu`-scaled workers directly into independently sorted Vortex
//!   parts.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use arrow::array::RecordBatch;
use arrow::compute::take;
use datafusion::execution::memory_pool::{MemoryPool, MemoryReservation};
use iceberg::spec::DataFile;
use object_store::ObjectStore;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wyrd_spec::auth::Attribution;
use wyrd_spec::ids::{CardUid, DataTenantId};
use wyrd_spec::request_id::RequestId;

use crate::catalog::{PhysicalPartition, TableDefinition};
use crate::contracts::StampedAttribution;
use crate::scribe::execution_lanes::{
    ConformPlan, DecodeContext, enforce_dynamic_variants, stamp_correlation_columns,
};
use crate::tables::managed_columns::is_reserved_column;

use super::BulkIngestError;
use super::cluster_sort::{BatchOrder, ReservedKey, SortKeySpec, scaled_sort_chunk_bytes};
use super::ipc::{
    ReservedBatch, batch_buffer_bytes, govern_batch_preserving_governed_columns, reserve_pool_bytes,
};
pub(crate) use super::sealer::cleanup_uncommitted_objects;
use super::sealer::{
    SealerOutcome, SortWorkerGuard, StreamingSealer, UnsortedPartWorkerArgs, map_scribe_error,
    spawn_streaming_sealer, spawn_unsorted_part_worker,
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

/// Derives the per-part rolling threshold for sorted bulk loads from
/// `roll_target_bytes` and `effective_cpu`, targeting balanced multi-part
/// parallelism (`~8–16` independently sorted Vortex parts on 100M-row loads)
/// with no arbitrary cap.
#[must_use]
pub(crate) fn sorted_part_roll_target_bytes(roll_target_bytes: u64, effective_cpu: usize) -> u64 {
    let divisor = u64::try_from((effective_cpu.max(1) / 4).max(2)).unwrap_or(2);
    (roll_target_bytes / divisor).max(1)
}

/// Returns `true` when `definition` requires active sort verification /
/// in-memory sorted-part production (non-empty `sort_keys` other than a single
/// constant `wyrd_ingested_at` key).
#[must_use]
fn requires_active_sort(definition: &TableDefinition) -> bool {
    let sort_keys = definition.layout.sort_keys();
    !(sort_keys.is_empty()
        || (sort_keys.len() == 1 && sort_keys[0].column == wyrd_spec::vala::WYRD_INGESTED_AT))
}

/// Validates that `definition` satisfies bulk-load physical policy rules.
///
/// Bulk load honors declared `sort_keys` (verifying monotonic streams in `O(N)`
/// or sorting unsorted chunks in memory to emit independently sorted immutable
/// Vortex parts stamped with `sort_order_id`) and custom `time_column`
/// declarations, refusing only sort keys whose column is absent from the pinned
/// table schema.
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
    /// Tokio runtime handle used by [`RemoteObjectSink`](crate::scribe::parquet_writer::RemoteObjectSink)
    /// for multipart parts.
    pub(crate) runtime: tokio::runtime::Handle,
    /// Shared memory pool governing sink buffers, sort keys, and unsorted chunks.
    pub(crate) memory_pool: Arc<dyn MemoryPool>,
    /// Shared list of uploaded object keys (relative to warehouse) for
    /// immediate cleanup on error or client disconnect.
    pub(crate) uploaded_keys: Arc<Mutex<Vec<String>>>,
    /// Cancellation token signalling shutdown or reader abort.
    pub(crate) cancel: CancellationToken,
    /// Effective CPU budget from [`crate::resources::BifrostRuntimeResources`]
    /// governing concurrent Vortex sealers and unsorted-chunk sort workers.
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

/// Returns the `effective_cpu`-scaled concurrent Vortex file sealer /
/// unsorted-chunk sort worker limit (`(effective_cpu / 2).max(2)`).
#[must_use]
fn max_concurrent_sealers(effective_cpu: usize) -> usize {
    (effective_cpu.max(1) / 2).max(2)
}

/// Per-partition state for sorted tables producing independently sorted
/// immutable Vortex parts with zero `/tmp` spill.
struct SortedPartitionState {
    /// Compiled sort specification for order verification and worker cloning.
    spec: SortKeySpec,
    /// Stamped Arrow schema for this partition.
    schema: arrow::datatypes::SchemaRef,
    /// Highest sort key written into this partition's currently open
    /// [`StreamingSealer`], used to detect cross-batch wraparounds in `O(1)`.
    active_last_key: Option<ReservedKey>,
    /// In-memory buffer of genuinely unsorted batches awaiting chunk dispatch.
    unsorted_chunks: Vec<ReservedBatch>,
    /// Total reserved backing bytes currently held in `unsorted_chunks`.
    unsorted_bytes: usize,
    /// `MemoryPool`-derived byte budget triggering concurrent chunk sort dispatch.
    unsorted_chunk_budget: usize,
}

/// Stateful bulk-load write pipeline executing on a blocking thread.
///
/// Owns schema conformance state, active per-partition streaming Vortex
/// sealers, bounded background sealing handles, per-partition sorted state,
/// concurrent unsorted-chunk workers, and accumulated output statistics.
struct BulkWriterState {
    /// Immutable parameters shared across concurrent Vortex sealer threads.
    params: Arc<BulkWriterParams>,
    /// Maximum concurrent background Vortex sealers / unsorted-chunk workers.
    sealer_limit: usize,
    /// Cached schema conformance plan keyed by incoming batch schema.
    conform_plan: Option<(arrow::datatypes::SchemaRef, ConformPlan)>,
    /// Active per-partition background streaming Vortex sealers.
    open_sealers: BTreeMap<PhysicalPartition, StreamingSealer>,
    /// Rolled files currently finishing Vortex encoding/sealing in the background.
    sealing_handles: Vec<std::thread::JoinHandle<SealerOutcome>>,
    /// Per-partition monotonic verification and unsorted-chunk state when the
    /// table declares non-trivial `sort_keys`.
    sorted_partitions: BTreeMap<PhysicalPartition, SortedPartitionState>,
    /// Concurrent in-memory unsorted-chunk sort workers guarded for
    /// deterministic cancellation and settlement.
    sort_workers: SortWorkerGuard,
    /// Per-partition atomic file ordinal generators shared between streaming
    /// sealers and concurrent unsorted-part workers.
    ordinal_counters: BTreeMap<PhysicalPartition, Arc<AtomicU32>>,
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
        let sort_workers = SortWorkerGuard::with_runtime(params.cancel.clone(), &params.runtime);
        let sealer_limit = max_concurrent_sealers(params.effective_cpu);
        Self {
            params: Arc::new(params),
            sealer_limit,
            conform_plan: None,
            open_sealers: BTreeMap::new(),
            sealing_handles: Vec::new(),
            sorted_partitions: BTreeMap::new(),
            sort_workers,
            ordinal_counters: BTreeMap::new(),
            completed_files: Vec::new(),
            total_rows: 0,
            total_bytes: 0,
        }
    }

    /// Returns the shared atomic ordinal counter for `partition`.
    fn ordinal_counter(&mut self, partition: &PhysicalPartition) -> Arc<AtomicU32> {
        Arc::clone(
            self.ordinal_counters
                .entry(partition.clone())
                .or_insert_with(|| Arc::new(AtomicU32::new(0))),
        )
    }

    /// Allocates the next collision-free file ordinal for `partition`.
    fn alloc_ordinal(&mut self, partition: &PhysicalPartition) -> u32 {
        self.ordinal_counter(partition)
            .fetch_add(1, Ordering::Relaxed)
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

    /// Records completed parts returned by a concurrent unsorted-part worker.
    fn record_sorted_parts(&mut self, parts: Vec<(PhysicalPartition, u32, DataFile, u64)>) {
        for (partition, ordinal, data_file, file_size) in parts {
            self.total_rows = self.total_rows.saturating_add(data_file.record_count());
            self.total_bytes = self.total_bytes.saturating_add(file_size);
            self.completed_files.push((partition, ordinal, data_file));
        }
    }

    /// Opportunistically harvests any already-finished unsorted-part workers.
    fn harvest_finished_sort_workers(&mut self) -> Result<(), BulkIngestError> {
        let parts = self.sort_workers.collect_finished()?;
        self.record_sorted_parts(parts);
        Ok(())
    }

    /// Joins the oldest in-flight unsorted-part worker and records its parts.
    fn harvest_oldest_sort_worker(&mut self) -> Result<(), BulkIngestError> {
        let parts = self.sort_workers.join_oldest()?;
        self.record_sorted_parts(parts);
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
            self.sealing_handles.push(handle);
            self.drain_sealing_handles(self.sealer_limit)?;
        }
        Ok(())
    }

    /// Sends one memory-reserved `slice` to `partition`'s active background
    /// Vortex sealer (spawning one if none is open) and returns `true` when
    /// the part has reached `roll_target_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError`] on cancellation, partition cap overflow, or
    /// sealer thread failure.
    fn send_to_partition_sealer(
        &mut self,
        partition: &PhysicalPartition,
        slice: ReservedBatch,
        roll_target_bytes: u64,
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
            let ordinal = self.alloc_ordinal(partition);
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
                    Err(BulkIngestError::CapacityExceeded { .. })
                        if self.sort_workers.len() > 0 =>
                    {
                        self.harvest_oldest_sort_worker()?;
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
                Some(effective >= roll_target_bytes)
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
    /// Vortex sealer, rolling whenever `estimated_size() >= roll_target_bytes`.
    fn write_partition_slice(
        &mut self,
        partition: &PhysicalPartition,
        slice: ReservedBatch,
    ) -> Result<(), BulkIngestError> {
        let roll_target = self.params.roll_target_bytes;
        if self.send_to_partition_sealer(partition, slice, roll_target)? {
            self.retire_streaming_sealer(partition)?;
        }
        Ok(())
    }

    /// Dispatches one admitted unsorted chunk for `partition` onto a concurrent
    /// in-memory sort-and-seal worker, applying backpressure at `sealer_limit`.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError`] when harvesting a previously spawned sort
    /// worker fails or when spawning the new unsorted-part worker fails
    /// (including cancellation, memory pool refusal, or thread-spawn failure).
    fn dispatch_unsorted_chunk(
        &mut self,
        partition: &PhysicalPartition,
        schema: arrow::datatypes::SchemaRef,
        spec: SortKeySpec,
        chunks: Vec<ReservedBatch>,
        roll_target_bytes: u64,
    ) -> Result<(), BulkIngestError> {
        if chunks.is_empty() {
            return Ok(());
        }
        self.harvest_finished_sort_workers()?;
        while self.sort_workers.len() >= self.sealer_limit {
            self.harvest_oldest_sort_worker()?;
        }
        let ordinal_counter = self.ordinal_counter(partition);
        let handle = spawn_unsorted_part_worker(UnsortedPartWorkerArgs {
            params: Arc::clone(&self.params),
            partition: partition.clone(),
            ordinal_counter,
            schema,
            spec,
            chunks,
            roll_target_bytes,
            worker_cancel: self.sort_workers.cancel_flag(),
        })?;
        self.sort_workers.push(handle);
        Ok(())
    }

    /// Streams one monotonic `slice` into `partition`'s active [`StreamingSealer`],
    /// retiring the sealer first if `first_key` wraps below the active part's
    /// `active_last_key` and retiring after send if `roll_target` is reached.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError`] on cancellation, partition cap overflow,
    /// memory pool refusal, or background Vortex sealer thread failure when
    /// sending or retiring the partition sealer.
    fn stream_monotonic_sorted_slice(
        &mut self,
        partition: &PhysicalPartition,
        slice: ReservedBatch,
        first_key: &ReservedKey,
        last_key: ReservedKey,
        roll_target: u64,
        force_retire_after: bool,
    ) -> Result<(), BulkIngestError> {
        let wraps_previous = self
            .sorted_partitions
            .get(partition)
            .and_then(|state| state.active_last_key.as_ref())
            .is_some_and(|prev| prev > first_key);
        if wraps_previous {
            self.retire_streaming_sealer(partition)?;
            if let Some(state) = self.sorted_partitions.get_mut(partition) {
                state.active_last_key = None;
            }
        }

        let should_roll = self.send_to_partition_sealer(partition, slice, roll_target)?;
        if force_retire_after || should_roll {
            drop(last_key);
            self.retire_streaming_sealer(partition)?;
            if let Some(state) = self.sorted_partitions.get_mut(partition) {
                state.active_last_key = None;
            }
        } else if let Some(state) = self.sorted_partitions.get_mut(partition) {
            state.active_last_key = Some(last_key);
        }
        Ok(())
    }

    /// Buffers `slice` in `partition`'s in-memory unsorted chunk queue and
    /// dispatches it to a concurrent sort-and-seal worker once the buffered
    /// bytes reach `unsorted_chunk_budget`.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError`] when cloning the partition's [`SortKeySpec`]
    /// for a worker fails or when [`Self::dispatch_unsorted_chunk`] fails.
    fn buffer_unsorted_slice(
        &mut self,
        partition: &PhysicalPartition,
        slice: ReservedBatch,
        roll_target: u64,
    ) -> Result<(), BulkIngestError> {
        let maybe_dispatch = {
            let state = self
                .sorted_partitions
                .get_mut(partition)
                .expect("sorted partition state exists");
            let bytes = slice.reserved_bytes();
            state.unsorted_chunks.push(slice);
            state.unsorted_bytes = state.unsorted_bytes.saturating_add(bytes);
            if state.unsorted_bytes >= state.unsorted_chunk_budget {
                let chunks = std::mem::take(&mut state.unsorted_chunks);
                state.unsorted_bytes = 0;
                let worker_spec = state.spec.clone_for_worker()?;
                Some((Arc::clone(&state.schema), worker_spec, chunks))
            } else {
                None
            }
        };
        if let Some((schema, worker_spec, chunks)) = maybe_dispatch {
            self.dispatch_unsorted_chunk(partition, schema, worker_spec, chunks, roll_target)?;
        }
        Ok(())
    }

    /// Verifies cluster-key order on `slice` for a sorted table and routes it
    /// directly into streaming sorted Vortex parts (for monotonic batches and
    /// single-wraparound batches on an already-open streaming sealer) or into
    /// the partition's in-memory unsorted chunk buffer (for genuinely unsorted
    /// batches and cold-start single-wraparound batches).
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::CapacityExceeded`] on partition cap overflow
    /// or memory pool refusal, [`BulkIngestError::UnsupportedPolicy`] if sort
    /// key compilation fails, or [`BulkIngestError`] from order inspection,
    /// streaming sealer delivery, or unsorted-chunk worker dispatch.
    fn write_sorted_partition_slice(
        &mut self,
        partition: &PhysicalPartition,
        slice: ReservedBatch,
    ) -> Result<(), BulkIngestError> {
        if slice.batch.num_rows() == 0 {
            return Ok(());
        }
        self.harvest_finished_sort_workers()?;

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
            let unsorted_chunk_budget = scaled_sort_chunk_bytes(&self.params.memory_pool);
            self.sorted_partitions.insert(
                partition.clone(),
                SortedPartitionState {
                    spec,
                    schema: slice.batch.schema(),
                    active_last_key: None,
                    unsorted_chunks: Vec::new(),
                    unsorted_bytes: 0,
                    unsorted_chunk_budget,
                },
            );
        }

        let order = self
            .sorted_partitions
            .get(partition)
            .expect("sorted partition state just inserted")
            .spec
            .inspect_batch_order_reserved(&slice.batch, &self.params.memory_pool)?;
        let Some(order) = order else {
            return Ok(());
        };

        let roll_target =
            sorted_part_roll_target_bytes(self.params.roll_target_bytes, self.params.effective_cpu);

        match order {
            BatchOrder::Monotonic {
                first_key,
                last_key,
            } => {
                self.stream_monotonic_sorted_slice(
                    partition,
                    slice,
                    &first_key,
                    last_key,
                    roll_target,
                    false,
                )?;
            }
            BatchOrder::SingleWraparound {
                split_at,
                head_first_key,
                head_last_key,
                tail_first_key,
                tail_last_key,
            } => {
                if self.open_sealers.contains_key(partition) {
                    let (head, tail) = slice.split_at(split_at);
                    // Flush monotonic head into current part and retire it so the
                    // wrapped monotonic tail starts cleanly in a fresh sorted part.
                    self.stream_monotonic_sorted_slice(
                        partition,
                        head,
                        &head_first_key,
                        head_last_key,
                        roll_target,
                        true,
                    )?;
                    self.stream_monotonic_sorted_slice(
                        partition,
                        tail,
                        &tail_first_key,
                        tail_last_key,
                        roll_target,
                        false,
                    )?;
                } else {
                    drop((head_first_key, head_last_key, tail_first_key, tail_last_key));
                    self.buffer_unsorted_slice(partition, slice, roll_target)?;
                }
            }
            BatchOrder::Unsorted => {
                self.buffer_unsorted_slice(partition, slice, roll_target)?;
            }
        }
        Ok(())
    }

    /// Conforms `batch` to the registered table schema, reusing the cached
    /// [`ConformPlan`] while the incoming schema is unchanged and caching a
    /// newly built plan otherwise.
    ///
    /// # Errors
    ///
    /// Returns the mapped Scribe error when the plan cannot be built or
    /// applied.
    fn conform_batch(&mut self, batch: &RecordBatch) -> Result<RecordBatch, BulkIngestError> {
        match &self.conform_plan {
            Some((cached_schema, plan)) if cached_schema.as_ref() == batch.schema().as_ref() => {
                plan.apply(batch)
                    .map_err(|error| map_scribe_error(&self.params.table_fqn, error))
            }
            _ => {
                let plan =
                    ConformPlan::build(batch.schema().as_ref(), &self.params.definition.schema)
                        .map_err(|error| map_scribe_error(&self.params.table_fqn, error))?;
                let applied = plan
                    .apply(batch)
                    .map_err(|error| map_scribe_error(&self.params.table_fqn, error))?;
                self.conform_plan = Some((batch.schema(), plan));
                Ok(applied)
            }
        }
    }

    /// Validates, conforms, stamps, partitions, and transfers ownership of
    /// `reserved`'s [`MemoryPool`] reservation into either the sorted-part
    /// pipeline or the active streaming Vortex sealer.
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
        let transform_ws = reserve_pool_bytes(
            &self.params.memory_pool,
            "bifrost-bulk-writer-transform",
            transform_bound,
        )?;

        let conformed = self.conform_batch(&reserved.batch)?;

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
                self.write_sorted_partition_slice(&partition, slice)?;
            } else {
                self.write_partition_slice(&partition, slice)?;
            }
        }
        Ok(())
    }

    /// Dispatches any remaining buffered unsorted chunks, seals all remaining
    /// open partition writers at EOF, drains every background worker, and
    /// returns the finalized [`BulkWriteOutput`].
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::ShuttingDown`] on cancellation,
    /// [`BulkIngestError::InvalidStream`] when zero rows were written, or
    /// [`BulkIngestError::Internal`] / [`BulkIngestError::CapacityExceeded`]
    /// when sorting or sealing fails.
    fn finish(mut self, stream_ms: u64) -> Result<BulkWriteOutput, BulkIngestError> {
        let seal_drain_start = Instant::now();
        let roll_target =
            sorted_part_roll_target_bytes(self.params.roll_target_bytes, self.params.effective_cpu);

        let sorted_partitions = std::mem::take(&mut self.sorted_partitions);
        for (partition, state) in sorted_partitions {
            drop(state.active_last_key);
            if !state.unsorted_chunks.is_empty() {
                if self.params.cancel.is_cancelled() {
                    return Err(BulkIngestError::ShuttingDown);
                }
                let worker_spec = state.spec.clone_for_worker()?;
                self.dispatch_unsorted_chunk(
                    &partition,
                    state.schema,
                    worker_spec,
                    state.unsorted_chunks,
                    roll_target,
                )?;
            }
        }

        let open_partitions: Vec<PhysicalPartition> = self.open_sealers.keys().cloned().collect();
        for partition in open_partitions {
            if self.params.cancel.is_cancelled() {
                return Err(BulkIngestError::ShuttingDown);
            }
            self.retire_streaming_sealer(&partition)?;
        }

        while self.sort_workers.len() > 0 {
            self.harvest_oldest_sort_worker()?;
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

        let seal_drain_ms =
            u64::try_from(seal_drain_start.elapsed().as_millis()).unwrap_or(u64::MAX);
        tracing::info!(
            table = %self.params.table_fqn,
            bulk_op_id = %self.params.bulk_op_id,
            stream_ms,
            seal_drain_ms,
            parts_written = data_files.len(),
            rows_loaded = self.total_rows,
            bytes_written = self.total_bytes,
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
    /// Settles every in-flight background worker before releasing writer state.
    ///
    /// Clears buffered unsorted partition chunks first, cancels and joins any
    /// active unsorted-chunk sort workers, and then signals `params.cancel`,
    /// closes every open [`StreamingSealer`] channel, and joins all streaming
    /// and retired sealer threads so no background worker outlives
    /// `BulkWriterState`, continues uploading, or retains [`MemoryPool`]
    /// reservations after drop.
    fn drop(&mut self) {
        self.sorted_partitions.clear();
        if self.sort_workers.len() > 0 {
            self.sort_workers.cancel_and_join_all();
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
/// (verifying monotonic order or sorting unsorted chunks in memory into
/// independently sorted immutable Vortex parts with zero `/tmp` spill) and
/// seals all open writers at EOF.
///
/// # Errors
///
/// Returns [`BulkIngestError`] on reserved columns, schema mismatch, variant
/// contract violation, partition cap overflow, memory pool refusal, Vortex
/// encoding or object-store upload failure, cancellation, or an empty 0-row
/// stream.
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
mod tests;
