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
mod tests {
    use std::sync::atomic::AtomicBool;

    use arrow::datatypes::{DataType, Field, Schema};
    use wyrd_spec::vala::api::{
        NullOrderWire, PartitionFieldWire, PartitionTransformWire, PhysicalLayoutWire,
        SortDirectionWire, SortKeyWire,
    };
    use wyrd_spec::vala::ids::TableVersion;
    use wyrd_spec::vala::{WYRD_INGESTED_AT, WYRD_REQUEST_ID};

    use crate::bulk::sealer::{SortPartOutcome, relativize_uri};
    use crate::catalog::PartitionScheme;
    use crate::catalog::layout::PhysicalLayout;

    use super::*;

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

    /// When one concurrent unsorted-part worker returns an error,
    /// [`SortWorkerGuard`] signals cancellation to every sibling worker and
    /// joins all of them before returning the error.
    #[test]
    fn sort_worker_guard_cancels_and_joins_all_siblings_on_error() {
        let parent_cancel = CancellationToken::new();
        let mut guard = SortWorkerGuard::new(parent_cancel.clone());
        let cancel_flag = guard.cancel_flag();

        let failing = std::thread::spawn(|| -> SortPartOutcome {
            Err(BulkIngestError::Internal {
                detail: "simulated sort worker failure".to_owned(),
            })
        });
        guard.push(failing);

        let mut sibling_exited = Vec::new();
        for _ in 0..3 {
            let flag = Arc::clone(&cancel_flag);
            let exited = Arc::new(AtomicBool::new(false));
            let exited_clone = Arc::clone(&exited);
            let handle = std::thread::spawn(move || -> SortPartOutcome {
                while !flag.load(Ordering::Acquire) {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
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
        assert!(cancel_flag.load(Ordering::Acquire));
        assert!(parent_cancel.is_cancelled());
        assert_eq!(guard.len(), 0);
        for (idx, exited) in sibling_exited.iter().enumerate() {
            assert!(
                exited.load(Ordering::Acquire),
                "sibling worker {idx} must be joined before join_oldest() returns"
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
            PhysicalLayout::resolve("bifrost.datasets.sorted_parts", &arrow_schema, Some(&wire))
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

    /// Reads every Vortex part in `output.data_files`, asserts each file is
    /// non-empty, internally non-decreasing in `group_key`, and stamped with
    /// `expected_sort_order_id`, returning all decoded keys across all parts.
    fn decode_and_verify_sorted_parts(
        warehouse_root: &std::path::Path,
        output: &BulkWriteOutput,
        expected_sort_order_id: i32,
    ) -> Vec<i64> {
        let warehouse = format!("file://{}", warehouse_root.display());
        let mut all_keys = Vec::new();
        for df in &output.data_files {
            assert_eq!(
                df.sort_order_id(),
                Some(expected_sort_order_id),
                "every committed DataFile must stamp sort_order_id"
            );
            let rel = relativize_uri(&warehouse, df.file_path()).expect("relativize");
            let full_path = warehouse_root.join(rel);
            let run = crate::vortex::SealedRun::open_recovered(&full_path)
                .expect("open written vortex part");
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
            assert!(!file_keys.is_empty(), "written part must be non-empty");
            for w in file_keys.windows(2) {
                assert!(
                    w[0] <= w[1],
                    "physical rows inside part must be non-decreasing: {} > {}",
                    w[0],
                    w[1]
                );
            }
            all_keys.extend(file_keys);
        }
        all_keys
    }

    /// Option A (a): Monotonic multi-part load streams directly to
    /// independently sorted Vortex parts with zero `/tmp` spills, stamps
    /// `sort_order_id`, preserves all rows, and returns `pool.reserved() == 0`.
    #[test]
    fn monotonic_multi_part_load_streams_directly_to_sorted_vortex_parts() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn ObjectStore> = Arc::new(
            object_store::local::LocalFileSystem::new_with_prefix(dir.path()).expect("local store"),
        );
        let pool = crate::resources::bounded_memory_pool(64 << 20);
        let definition = sorted_test_table_definition();
        let warehouse = format!("file://{}", dir.path().display());

        let params = BulkWriterParams {
            tenant: DataTenantId::new_v7(),
            table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
            table_location: format!("{warehouse}/tables/monotonic_parts"),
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
            cancel: CancellationToken::new(),
            effective_cpu: 4,
        };

        let user_schema = Arc::new(Schema::new(vec![
            Field::new("group_key", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let (tx, rx) = mpsc::channel(16);
        let mut expected_keys = Vec::new();
        for batch_idx in 0..5_i64 {
            let keys: Vec<i64> = (0..256_i64).map(|i| batch_idx * 256 + i).collect();
            expected_keys.extend_from_slice(&keys);
            let payloads: Vec<String> = keys
                .iter()
                .map(|k| format!("mono-{k:05}-{}", "x".repeat(32)))
                .collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&user_schema),
                vec![
                    Arc::new(arrow::array::Int64Array::from(keys)),
                    Arc::new(arrow::array::StringArray::from(payloads)),
                ],
            )
            .expect("build batch");
            let reserved = ReservedBatch::try_new(batch, &pool, "test-mono").expect("reserve");
            tx.blocking_send(reserved).expect("send");
        }
        drop(tx);

        let output = run_bulk_writer(rx, params).expect("monotonic bulk load succeeds");
        assert_eq!(output.rows_loaded, 256 * 5);
        assert!(
            output.data_files.len() >= 2,
            "expected multiple rolled sorted parts, got {}",
            output.data_files.len()
        );
        assert_eq!(pool.reserved(), 0, "pool.reserved() must return to 0");

        let mut decoded = decode_and_verify_sorted_parts(dir.path(), &output, 1);
        decoded.sort_unstable();
        assert_eq!(decoded, expected_keys);
    }

    /// Option A (b): Both intra-batch `SingleWraparound` and cross-batch
    /// wraparound split cleanly into independently sorted Vortex parts with
    /// zero `/tmp` spill, stamped `sort_order_id`, exact row preservation, and
    /// `pool.reserved() == 0`.
    #[test]
    fn wraparound_load_splits_cleanly_into_independently_sorted_parts() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn ObjectStore> = Arc::new(
            object_store::local::LocalFileSystem::new_with_prefix(dir.path()).expect("local store"),
        );
        let pool = crate::resources::bounded_memory_pool(64 << 20);
        let definition = sorted_test_table_definition();
        let warehouse = format!("file://{}", dir.path().display());

        let params = BulkWriterParams {
            tenant: DataTenantId::new_v7(),
            table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
            table_location: format!("{warehouse}/tables/wraparound_parts"),
            warehouse_prefix: warehouse,
            definition,
            bulk_op_id: Uuid::now_v7(),
            attribution: Attribution::unresolved(),
            workload: None,
            request_id: RequestId::now_v7(),
            receipt_micros: 1_700_000_000_000_000,
            // Large roll target so parts roll ONLY due to wraparound splits.
            roll_target_bytes: 512 << 20,
            max_open_partitions: 8,
            objects: store,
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
            let payloads: Vec<String> = keys.iter().map(|k| format!("wrap-{k}")).collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&user_schema),
                vec![
                    Arc::new(arrow::array::Int64Array::from(keys.to_vec())),
                    Arc::new(arrow::array::StringArray::from(payloads)),
                ],
            )
            .expect("build batch");
            ReservedBatch::try_new(batch, &pool, "test-wrap").expect("reserve")
        };

        // Batch 0: monotonic [100..200)
        // Batch 1: intra-batch SingleWraparound [200..250, 10..60)
        // Batch 2: cross-batch wraparound [5..25) (5 < 59)
        let k0: Vec<i64> = (100..200).collect();
        let k1: Vec<i64> = (200..250).chain(10..60).collect();
        let k2: Vec<i64> = (5..25).collect();
        let mut expected: Vec<i64> = Vec::new();
        expected.extend_from_slice(&k0);
        expected.extend_from_slice(&k1);
        expected.extend_from_slice(&k2);
        expected.sort_unstable();

        let (tx, rx) = mpsc::channel(8);
        tx.blocking_send(make_batch(&k0)).expect("send k0");
        tx.blocking_send(make_batch(&k1)).expect("send k1");
        tx.blocking_send(make_batch(&k2)).expect("send k2");
        drop(tx);

        let output = run_bulk_writer(rx, params).expect("wraparound bulk load succeeds");
        assert_eq!(output.rows_loaded, expected.len() as u64);
        assert_eq!(
            output.data_files.len(),
            3,
            "expected 3 independently sorted parts (head+k0, wrap tail, cross-batch wrap)"
        );
        assert_eq!(pool.reserved(), 0, "pool.reserved() must return to 0");

        let mut decoded = decode_and_verify_sorted_parts(dir.path(), &output, 1);
        decoded.sort_unstable();
        assert_eq!(decoded, expected);
    }

    /// A cold-start `SingleWraparound` batch (such as a 2-row `[40, 30]`
    /// partition with no open streaming sealer) routes into the in-memory
    /// unsorted buffer and emits ONE sorted Vortex file rather than splitting
    /// into 1-row stub parts.
    #[test]
    fn cold_start_single_wraparound_routes_to_unsorted_buffer_for_single_part() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn ObjectStore> = Arc::new(
            object_store::local::LocalFileSystem::new_with_prefix(dir.path()).expect("local store"),
        );
        let pool = crate::resources::bounded_memory_pool(64 << 20);
        let definition = sorted_test_table_definition();
        let warehouse = format!("file://{}", dir.path().display());

        let params = BulkWriterParams {
            tenant: DataTenantId::new_v7(),
            table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
            table_location: format!("{warehouse}/tables/cold_wraparound"),
            warehouse_prefix: warehouse,
            definition,
            bulk_op_id: Uuid::now_v7(),
            attribution: Attribution::unresolved(),
            workload: None,
            request_id: RequestId::now_v7(),
            receipt_micros: 1_700_000_000_000_000,
            roll_target_bytes: 512 << 20,
            max_open_partitions: 8,
            objects: store,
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
        let batch = RecordBatch::try_new(
            user_schema,
            vec![
                Arc::new(arrow::array::Int64Array::from(vec![40, 30])),
                Arc::new(arrow::array::StringArray::from(vec!["row-40", "row-30"])),
            ],
        )
        .expect("build 2-row wraparound batch");
        let reserved = ReservedBatch::try_new(batch, &pool, "test-cold-wrap").expect("reserve");

        let (tx, rx) = mpsc::channel(2);
        tx.blocking_send(reserved).expect("send");
        drop(tx);

        let output = run_bulk_writer(rx, params).expect("cold-start wraparound load succeeds");
        assert_eq!(output.rows_loaded, 2);
        assert_eq!(
            output.data_files.len(),
            1,
            "cold-start SingleWraparound must sort into one Vortex file instead of two 1-row stubs"
        );
        assert_eq!(pool.reserved(), 0, "pool.reserved() must return to 0");

        let decoded = decode_and_verify_sorted_parts(dir.path(), &output, 1);
        assert_eq!(decoded, vec![30, 40]);
    }

    /// Option A (c): Unsorted load sorts admitted chunks in memory into
    /// independently sorted Vortex parts with stamped `sort_order_id`, exact
    /// row preservation, `CapacityExceeded` refusal on tight pools, and
    /// `pool.reserved() == 0` on both success and OOM refusal.
    #[test]
    fn unsorted_load_sorts_in_memory_chunks_and_refuses_tight_pool_cleanly() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn ObjectStore> = Arc::new(
            object_store::local::LocalFileSystem::new_with_prefix(dir.path()).expect("local store"),
        );
        let definition = sorted_test_table_definition();
        let user_schema = Arc::new(Schema::new(vec![
            Field::new("group_key", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));

        // 1. Success path with multi-part rolling.
        let pool = crate::resources::bounded_memory_pool(64 << 20);
        let warehouse = format!("file://{}", dir.path().display());
        let params = BulkWriterParams {
            tenant: DataTenantId::new_v7(),
            table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
            table_location: format!("{warehouse}/tables/unsorted_parts"),
            warehouse_prefix: warehouse.clone(),
            definition: Arc::clone(&definition),
            bulk_op_id: Uuid::now_v7(),
            attribution: Attribution::unresolved(),
            workload: None,
            request_id: RequestId::now_v7(),
            receipt_micros: 1_700_000_000_000_000,
            roll_target_bytes: 16 * 1024,
            max_open_partitions: 8,
            objects: Arc::clone(&store),
            runtime: rt.handle().clone(),
            memory_pool: Arc::clone(&pool),
            uploaded_keys: Arc::new(Mutex::new(Vec::new())),
            cancel: CancellationToken::new(),
            effective_cpu: 4,
        };

        let mut expected = Vec::new();
        let (tx, rx) = mpsc::channel(8);
        for batch_idx in 0..3_i64 {
            let keys: Vec<i64> = (0..3_000_i64)
                .map(|i| ((i * 37 + batch_idx * 13) % 500) - 250)
                .collect();
            expected.extend_from_slice(&keys);
            let payloads: Vec<String> = keys
                .iter()
                .enumerate()
                .map(|(i, k)| format!("unsorted-{batch_idx}-{i}-{k}-{}", "p".repeat(32)))
                .collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&user_schema),
                vec![
                    Arc::new(arrow::array::Int64Array::from(keys)),
                    Arc::new(arrow::array::StringArray::from(payloads)),
                ],
            )
            .expect("build unsorted batch");
            let reserved = ReservedBatch::try_new(batch, &pool, "test-unsorted").expect("reserve");
            tx.blocking_send(reserved).expect("send");
        }
        drop(tx);
        expected.sort_unstable();

        let output = run_bulk_writer(rx, params).expect("unsorted bulk load succeeds");
        assert_eq!(output.rows_loaded, 9_000);
        assert!(
            output.data_files.len() >= 2,
            "expected multiple sorted parts from unsorted load, got {}",
            output.data_files.len()
        );
        assert_eq!(pool.reserved(), 0, "pool.reserved() must return to 0");

        let mut decoded = decode_and_verify_sorted_parts(dir.path(), &output, 1);
        decoded.sort_unstable();
        assert_eq!(decoded, expected);

        // 2. Tight-pool OOM refusal path: refuses pre-allocation with
        //    CapacityExceeded and unwinds all reservations to 0.
        let tight_pool = crate::resources::bounded_memory_pool(128 * 1024);
        let tight_params = BulkWriterParams {
            tenant: DataTenantId::new_v7(),
            table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
            table_location: format!("{warehouse}/tables/unsorted_tight"),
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
            memory_pool: Arc::clone(&tight_pool),
            uploaded_keys: Arc::new(Mutex::new(Vec::new())),
            cancel: CancellationToken::new(),
            effective_cpu: 4,
        };
        let keys: Vec<i64> = (0..1_024_i64).map(|i| (i * 17) % 100).collect();
        let payloads: Vec<String> = vec!["z".repeat(48); 1_024];
        let tight_batch = RecordBatch::try_new(
            user_schema,
            vec![
                Arc::new(arrow::array::Int64Array::from(keys)),
                Arc::new(arrow::array::StringArray::from(payloads)),
            ],
        )
        .expect("tight batch");
        let reserved_tight =
            ReservedBatch::try_new(tight_batch, &tight_pool, "test-tight").expect("fits input");
        let (tx_tight, rx_tight) = mpsc::channel(4);
        tx_tight.blocking_send(reserved_tight).expect("send tight");
        drop(tx_tight);

        let err = run_bulk_writer(rx_tight, tight_params)
            .expect_err("tight pool must refuse unsorted bulk load");
        assert!(
            matches!(err, BulkIngestError::CapacityExceeded { .. }),
            "expected CapacityExceeded, got {err:?}"
        );
        assert_eq!(
            tight_pool.reserved(),
            0,
            "tight pool must return to 0 after CapacityExceeded"
        );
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
            table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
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

    /// Actual in-flight cancellation while the writer holds live reservations
    /// settles all background workers before returning `ShuttingDown` and
    /// releases all memory reservations back to zero.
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
            table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
            table_location: format!("{warehouse}/tables/in_flight_cancel"),
            warehouse_prefix: warehouse,
            definition,
            bulk_op_id: Uuid::now_v7(),
            attribution: Attribution::unresolved(),
            workload: None,
            request_id: RequestId::now_v7(),
            receipt_micros: 1_700_000_000_000_000,
            roll_target_bytes: 64 << 20,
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

    /// Pauses real streaming sealer and concurrent unsorted-part workers after
    /// they accept work, and verifies success, cancellation, worker error, and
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
            ObjectStore, ObjectStoreExt as _, PutMultipartOptions, PutOptions, PutPayload,
            PutResult, UploadPart, path::Path as ObjPath,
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
                table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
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
            if pool.reserved() == 0 {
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

        // Part 2: Concurrent unsorted-part worker siblings (`SortWorkerGuard` +
        // `spawn_unsorted_part_worker`). Sibling 0 finishes an upload before
        // Sibling 2 cancels, fails, or panics while Sibling 1 is paused in
        // `complete()`. All active worker guards must settle before downstream
        // cleanup deletes Sibling 0's already-uploaded object.
        for (name, sibling_action, trigger_cancel) in [
            ("sort-sibling-cancel", WorkerAction::WaitForCancel, true),
            ("sort-sibling-error", WorkerAction::Fail, false),
            ("sort-sibling-panic", WorkerAction::Panic, false),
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
                table_fqn: "bifrost.datasets.sorted_parts".to_owned(),
                table_location: format!("{warehouse}/tables/{name}"),
                warehouse_prefix: warehouse,
                definition: Arc::clone(&definition),
                bulk_op_id: Uuid::now_v7(),
                attribution: Attribution::unresolved(),
                workload: None,
                request_id: RequestId::now_v7(),
                receipt_micros: 1_700_000_000_000_000,
                roll_target_bytes: 16 << 20,
                max_open_partitions: 8,
                objects: Arc::clone(&gated_store),
                runtime: rt.handle().clone(),
                memory_pool: Arc::clone(&pool),
                uploaded_keys: Arc::clone(&uploaded_keys),
                cancel: cancel.clone(),
                effective_cpu: 4,
            });

            let stamped_schema = Arc::new(
                iceberg::arrow::schema_to_arrow_schema(&definition.schema).expect("stamped schema"),
            );
            let make_stamped_batch = |keys: &[i64]| -> RecordBatch {
                let user_batch = RecordBatch::try_new(
                    Arc::clone(&user_schema),
                    vec![
                        Arc::new(arrow::array::Int64Array::from(keys.to_vec())),
                        Arc::new(arrow::array::StringArray::from(vec![
                            "part-payload"
                                .to_owned();
                            keys.len()
                        ])),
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
            let spec = SortKeySpec::try_new(
                &params.table_fqn,
                &stamped_schema,
                definition.layout.sort_keys(),
            )
            .expect("sort spec");
            let sample = make_stamped_batch(&[1]);
            let partition = definition
                .partition_scheme
                .rows(&sample)
                .expect("partition rows")
                .partition(0)
                .expect("partition 0");

            let mut guard = SortWorkerGuard::with_runtime(cancel.clone(), rt.handle());
            for ord in 0..3_u32 {
                let unsorted_keys: Vec<i64> = (0..128_i64)
                    .map(|i| (i * 19 + i64::from(ord)) % 50)
                    .collect();
                let chunk = ReservedBatch::try_new(
                    make_stamped_batch(&unsorted_keys),
                    &pool,
                    "r3-sort-chunk",
                )
                .expect("reserve chunk");
                let handle = spawn_unsorted_part_worker(UnsortedPartWorkerArgs {
                    params: Arc::clone(&params),
                    partition: partition.clone(),
                    ordinal_counter: Arc::new(AtomicU32::new(ord)),
                    schema: Arc::clone(&stamped_schema),
                    spec: spec.clone_for_worker().expect("clone spec"),
                    chunks: vec![chunk],
                    roll_target_bytes: 16 << 20,
                    worker_cancel: guard.cancel_flag(),
                })
                .expect("spawn sort worker");
                guard.push(handle);
            }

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
                    "{name}: expected Sibling 0 to finish upload before sibling failure"
                ));
            }
            if *state.entered.borrow() < 3 {
                failures.push(format!(
                    "{name}: expected 3 sort workers in complete(), saw {}",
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
                    "{name}: pool.reserved() == 0 while sort workers paused"
                ));
            }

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
            drop(guard);
            let elapsed = start.elapsed();
            if join_err.is_none() {
                failures.push(format!("{name}: expected sort worker cancel/error/panic"));
            }
            if elapsed >= std::time::Duration::from_millis(1500) {
                failures.push(format!(
                    "{name}: sibling failure took {elapsed:?} to settle Sibling 1"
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
}
