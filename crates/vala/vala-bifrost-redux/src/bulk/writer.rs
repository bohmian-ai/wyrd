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

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use arrow::array::RecordBatch;
use arrow::compute::take;
use datafusion::execution::memory_pool::MemoryPool;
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
    BULK_ROW_BLOCK_SIZE, BifrostVortexWriter, SharedOnPairParsers, VORTEX_EXTENSION,
    VortexWriterOptions,
};

use super::BulkIngestError;
use super::ipc::ReservedBatch;

/// Maximum number of incoming non-empty batches buffered before one-shot
/// stratified [`SharedOnPairParsers::train_from_batches`] pre-training runs.
const PRETRAIN_WINDOW_MAX_BATCHES: usize = 32;

/// Maximum cumulative reserved batch bytes buffered before one-shot stratified
/// [`SharedOnPairParsers::train_from_batches`] pre-training runs (`64 MiB`).
const PRETRAIN_WINDOW_MAX_BYTES: usize = 64 * 1024 * 1024;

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

/// Validates that `definition` satisfies bulk-load physical policy rules.
///
/// Bulk load streams batches directly into Vortex without sorting rows. A table
/// whose sort order is empty or sorts solely on [`wyrd_spec::vala::WYRD_INGESTED_AT`]
/// (which bulk load stamps with one constant `PostgreSQL`-anchored instant per
/// load, making every output file trivially sorted by construction) is
/// accepted. Any other `sort_keys` declaration is rejected with
/// [`BulkIngestError::UnsupportedPolicy`] so bulk load never silently writes
/// unsorted data tagged with a sorted table's `sort_order_id`.
///
/// # Errors
///
/// Returns [`BulkIngestError::UnsupportedPolicy`] when `definition` declares
/// non-trivial `sort_keys` (any sort key other than a single
/// [`wyrd_spec::vala::WYRD_INGESTED_AT`] key).
pub(crate) fn validate_bulk_table_policy(
    table_fqn: &str,
    definition: &TableDefinition,
) -> Result<(), BulkIngestError> {
    let sort_keys = definition.layout.sort_keys();
    let trivially_sorted = sort_keys.is_empty()
        || (sort_keys.len() == 1 && sort_keys[0].column == wyrd_spec::vala::WYRD_INGESTED_AT);
    if !trivially_sorted {
        return Err(BulkIngestError::UnsupportedPolicy {
            table: table_fqn.to_owned(),
            detail: "bulk load does not support tables declaring custom sort_keys".to_owned(),
        });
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

/// Stateful bulk-load write pipeline executing on a blocking thread.
///
/// Owns schema conformance state, the job-wide [`SharedOnPairParsers`] cache,
/// active per-partition Vortex writers, and accumulated output statistics.
struct BulkWriterState {
    /// Immutable parameters for this bulk-load invocation.
    params: BulkWriterParams,
    /// Cached schema conformance plan keyed by incoming batch schema.
    conform_plan: Option<(arrow::datatypes::SchemaRef, ConformPlan)>,
    /// Shared per-job `OnPair` parser registry reused across all partitions and
    /// rolled output files.
    shared_onpair_parsers: Arc<SharedOnPairParsers>,
    /// Active per-partition streaming Vortex writers.
    open_writers: BTreeMap<PhysicalPartition, OpenPartitionWriter>,
    /// Next sequential file ordinal per physical partition.
    next_ordinals: BTreeMap<PhysicalPartition, u32>,
    /// Completed Iceberg `DataFile` entries from rolled and sealed writers.
    data_files: Vec<DataFile>,
    /// Total rows written across all partitions and files.
    total_rows: u64,
    /// Total encoded bytes written across all sealed files.
    total_bytes: u64,
}

impl BulkWriterState {
    /// Initializes an empty writer state for `params`.
    fn new(params: BulkWriterParams) -> Self {
        Self {
            params,
            conform_plan: None,
            shared_onpair_parsers: Arc::new(SharedOnPairParsers::new()),
            open_writers: BTreeMap::new(),
            next_ordinals: BTreeMap::new(),
            data_files: Vec::new(),
            total_rows: 0,
            total_bytes: 0,
        }
    }

    /// Runs one-shot stratified `OnPair` pre-training across `pretrain_window`,
    /// then drains and writes every buffered batch in arrival order.
    ///
    /// On error or cancellation, `Drain::drop` drops any remaining buffered
    /// batches so their [`MemoryPool`] reservations are released immediately.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError`] on cancellation or if writing any buffered
    /// batch fails.
    fn flush_pretrain_window(
        &mut self,
        pretrain_window: &mut Vec<ReservedBatch>,
    ) -> Result<(), BulkIngestError> {
        let batches: Vec<RecordBatch> = pretrain_window
            .iter()
            .map(|reserved| reserved.batch.clone())
            .collect();
        self.shared_onpair_parsers.train_from_batches(&batches);
        drop(batches);
        for reserved in pretrain_window.drain(..) {
            if self.params.cancel.is_cancelled() {
                return Err(BulkIngestError::ShuttingDown);
            }
            self.write_batch(reserved)?;
        }
        Ok(())
    }

    /// Validates, conforms, stamps, partitions, and writes one non-empty
    /// `reserved` batch, releasing its [`MemoryPool`] reservation on return.
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError`] on reserved columns, schema mismatch,
    /// variant contract violation, partition cap overflow, Vortex encoding or
    /// object-store upload failure, or cancellation.
    fn write_batch(&mut self, reserved: ReservedBatch) -> Result<(), BulkIngestError> {
        let batch = reserved.batch;
        reject_caller_reserved_columns(batch.schema().as_ref())?;

        // Build or reuse the schema conformance plan for this batch shape.
        let conformed = match &self.conform_plan {
            Some((cached_schema, plan)) if cached_schema.as_ref() == batch.schema().as_ref() => {
                plan.apply(&batch)
                    .map_err(|error| map_scribe_error(&self.params.table_fqn, error))?
            }
            _ => {
                let plan =
                    ConformPlan::build(batch.schema().as_ref(), &self.params.definition.schema)
                        .map_err(|error| map_scribe_error(&self.params.table_fqn, error))?;
                let applied = plan
                    .apply(&batch)
                    .map_err(|error| map_scribe_error(&self.params.table_fqn, error))?;
                self.conform_plan = Some((batch.schema(), plan));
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
        let stamped =
            crate::tables::stamp_registered_field_ids(&stamped, &self.params.definition.schema)
                .map_err(|_| BulkIngestError::SchemaMismatch {
                    table: self.params.table_fqn.clone(),
                })?;

        let slices = split_batch_by_physical_partition(&stamped, &self.params.definition)?;
        for (partition, slice) in slices {
            if self.params.cancel.is_cancelled() {
                return Err(BulkIngestError::ShuttingDown);
            }
            if !self.open_writers.contains_key(&partition) {
                if self.open_writers.len() >= self.params.max_open_partitions {
                    return Err(BulkIngestError::CapacityExceeded {
                        detail: format!(
                            "bulk load exceeded maximum open partition writers ({})",
                            self.params.max_open_partitions
                        ),
                    });
                }
                let ordinal = *self.next_ordinals.entry(partition.clone()).or_insert(0);
                let opened = open_partition_writer(
                    &self.params,
                    &partition,
                    ordinal,
                    slice.schema(),
                    &self.shared_onpair_parsers,
                )?;
                self.open_writers.insert(partition.clone(), opened);
            }

            let writer_entry = self
                .open_writers
                .get_mut(&partition)
                .expect("partition writer was just inserted or existed");
            let slice_rows = u64::try_from(slice.num_rows()).unwrap_or(u64::MAX);
            writer_entry
                .writer
                .write(&slice)
                .map_err(|error| BulkIngestError::Internal {
                    detail: format!(
                        "Vortex encode failed for {}: {error}",
                        self.params.table_fqn
                    ),
                })?;
            writer_entry.rows = writer_entry.rows.saturating_add(slice_rows);
            self.total_rows = self.total_rows.saturating_add(slice_rows);

            if writer_entry.writer.estimated_size() >= self.params.roll_target_bytes {
                let finished = self
                    .open_writers
                    .remove(&partition)
                    .expect("open partition writer exists");
                let next_ord = self.next_ordinals.entry(partition.clone()).or_insert(0);
                *next_ord = next_ord.saturating_add(1);
                let (data_file, file_size) =
                    seal_partition_writer(&self.params, &partition, finished)?;
                self.total_bytes = self.total_bytes.saturating_add(file_size);
                self.data_files.push(data_file);
            }
        }
        // `reserved` drops here, immediately returning batch memory to `memory_pool`.
        Ok(())
    }

    /// Seals all remaining open partition writers at EOF and returns the
    /// finalized [`BulkWriteOutput`].
    ///
    /// # Errors
    ///
    /// Returns [`BulkIngestError::ShuttingDown`] on cancellation,
    /// [`BulkIngestError::InvalidStream`] when zero rows were written, or
    /// [`BulkIngestError::Internal`] when sealing fails.
    fn finish(mut self) -> Result<BulkWriteOutput, BulkIngestError> {
        for (partition, open_writer) in self.open_writers {
            if self.params.cancel.is_cancelled() {
                return Err(BulkIngestError::ShuttingDown);
            }
            let (data_file, file_size) =
                seal_partition_writer(&self.params, &partition, open_writer)?;
            self.total_bytes = self.total_bytes.saturating_add(file_size);
            self.data_files.push(data_file);
        }

        if self.total_rows == 0 || self.data_files.is_empty() {
            return Err(BulkIngestError::InvalidStream {
                detail: "Arrow IPC stream contained zero rows".to_owned(),
            });
        }

        Ok(BulkWriteOutput {
            data_files: self.data_files,
            rows_loaded: self.total_rows,
            bytes_written: self.total_bytes,
        })
    }
}

/// Runs the synchronous bulk-load write pipeline on a blocking thread.
///
/// Buffers the leading non-empty batches into a bounded pre-training window
/// (capped at [`PRETRAIN_WINDOW_MAX_BATCHES`] and [`PRETRAIN_WINDOW_MAX_BYTES`]
/// using each batch's existing [`MemoryPool`] reservation), trains
/// [`SharedOnPairParsers`] across the window via
/// [`SharedOnPairParsers::train_from_batches`], drains those batches in order,
/// and streams all subsequent batches directly to per-partition Vortex writers,
/// rolling files sequentially when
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
    let mut pretrain_window: Vec<ReservedBatch> = Vec::new();
    let mut pretrain_window_bytes: usize = 0;
    let mut pretrain_done = false;

    while let Some(reserved) = rx.blocking_recv() {
        if state.params.cancel.is_cancelled() {
            drop(pretrain_window);
            return Err(BulkIngestError::ShuttingDown);
        }
        if reserved.batch.num_rows() == 0 {
            continue;
        }

        if !pretrain_done {
            let reserved_bytes = reserved.reservation.size();
            let tracked_bytes = if reserved_bytes > 0 {
                reserved_bytes
            } else {
                reserved.batch.get_array_memory_size()
            };

            if pretrain_window.is_empty() && tracked_bytes >= PRETRAIN_WINDOW_MAX_BYTES {
                state
                    .shared_onpair_parsers
                    .train_from_batches(std::slice::from_ref(&reserved.batch));
                pretrain_done = true;
                state.write_batch(reserved)?;
                continue;
            }

            if !pretrain_window.is_empty()
                && pretrain_window_bytes.saturating_add(tracked_bytes) > PRETRAIN_WINDOW_MAX_BYTES
            {
                state.flush_pretrain_window(&mut pretrain_window)?;
                pretrain_done = true;
                state.write_batch(reserved)?;
                continue;
            }

            pretrain_window_bytes = pretrain_window_bytes.saturating_add(tracked_bytes);
            pretrain_window.push(reserved);

            if pretrain_window.len() >= PRETRAIN_WINDOW_MAX_BATCHES
                || pretrain_window_bytes >= PRETRAIN_WINDOW_MAX_BYTES
            {
                state.flush_pretrain_window(&mut pretrain_window)?;
                pretrain_done = true;
            }
            continue;
        }

        state.write_batch(reserved)?;
    }

    if state.params.cancel.is_cancelled() {
        drop(pretrain_window);
        return Err(BulkIngestError::ShuttingDown);
    }

    if !pretrain_done && !pretrain_window.is_empty() {
        state.flush_pretrain_window(&mut pretrain_window)?;
    }

    state.finish()
}

/// Splits `batch` into one sub-batch per distinct [`PhysicalPartition`].
///
/// Fast-paths single-partition batches with zero row copying.
///
/// # Errors
///
/// Returns [`BulkIngestError::InvalidStream`] when any row has a null or
/// out-of-range partition key, or [`BulkIngestError::Internal`] on Arrow take
/// failure.
fn split_batch_by_physical_partition(
    batch: &RecordBatch,
    definition: &TableDefinition,
) -> Result<Vec<(PhysicalPartition, RecordBatch)>, BulkIngestError> {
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
        return Ok(vec![(partition, batch.clone())]);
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
    Ok(slices)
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
    shared_onpair_parsers: &Arc<SharedOnPairParsers>,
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

    let writer = BifrostVortexWriter::try_new_with_options(
        sink,
        schema.as_ref(),
        &uri,
        VortexWriterOptions {
            time_column: Some(params.definition.layout.time_column()),
            sort_keys: &[],
            bloom_columns: params.definition.layout.bloom_columns(),
            row_block_size: Some(BULK_ROW_BLOCK_SIZE),
            compression_preset: None,
            parallel_encode: true,
            shared_onpair_parsers: Some(Arc::clone(shared_onpair_parsers)),
        },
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

    /// Non-trivial `sort_keys` are explicitly rejected with `UnsupportedPolicy`,
    /// while the default `wyrd_ingested_at` layout passes validation.
    #[test]
    fn non_empty_sort_keys_rejected() {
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
        let err = validate_bulk_table_policy("bifrost.datasets.events", &sorted)
            .expect_err("sorted table must be rejected");
        assert!(matches!(err, BulkIngestError::UnsupportedPolicy { .. }));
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

    /// Builds a registered user-table [`TableDefinition`] carrying `id` and
    /// `url` plus all managed columns, partitioned by `wyrd_ingested_at` day.
    ///
    /// # Panics
    ///
    /// Panics if converting the fixture Arrow schema to Iceberg or resolving
    /// its physical layout/partition scheme fails.
    fn make_url_table_definition() -> Arc<TableDefinition> {
        let user_fields = vec![
            Field::new("id", DataType::Int64, false),
            Field::new("url", DataType::Utf8, true),
        ];
        let full_arrow = Schema::new(crate::tables::managed_columns::ensure_managed_columns(
            user_fields,
        ));
        let iceberg_schema =
            Arc::new(crate::tables::iceberg_schema_for(&full_arrow).expect("iceberg schema"));
        let arrow_schema =
            iceberg::arrow::schema_to_arrow_schema(&iceberg_schema).expect("arrow schema");
        let wire = PhysicalLayoutWire {
            time_column: None,
            partition_by: vec![PartitionFieldWire {
                column: WYRD_INGESTED_AT.to_owned(),
                transform: PartitionTransformWire::Day,
                buckets: None,
                width: None,
            }],
            sort_keys: Vec::new(),
            bloom_columns: Vec::new(),
        };
        let layout = PhysicalLayout::resolve("bifrost.datasets.urls", &arrow_schema, Some(&wire))
            .expect("layout builds");
        let partition_scheme = PartitionScheme::of_wire(&wire, 0).expect("scheme builds");
        Arc::new(TableDefinition {
            table_version: TableVersion::INITIAL,
            spec_id: 0,
            sort_order_id: 0,
            schema: iceberg_schema,
            layout,
            partition_scheme,
        })
    }

    /// Verifies that [`run_bulk_writer`]'s bounded pre-training window works
    /// losslessly for both small loads (`< 32` batches, EOF flush) and large
    /// loads (`> 32` batches, window flush + streaming continuation), releases
    /// all `MemoryPool` reservations, and produces byte-identical `OnPair`
    /// dictionary tables across batches and rolled output files.
    ///
    /// # Panics
    ///
    /// Panics if running the writer, opening written `.vortex` files, or
    /// decoding/verifying rows fails.
    #[test]
    fn pretrain_window_small_eof_and_large_window_flush_lossless_shared_onpair() {
        use arrow::array::{Int64Array, StringArray};
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryConsumer};
        use object_store::memory::InMemory;
        use wyrd_spec::auth::PrincipalId;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test runtime");

        let definition = make_url_table_definition();
        let input_schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("url", DataType::Utf8, true),
        ]));

        let run_case = |num_batches: usize, rows_per_batch: usize, roll_target: u64| {
            let objects: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
            let memory_pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(256 << 20));
            let tenant = DataTenantId::new_v7();
            let warehouse = "memory://warehouse";
            let table_location = format!("{warehouse}/bifrost/datasets/urls");
            let (tx, rx) = mpsc::channel::<ReservedBatch>(64);

            let mut expected_ids: Vec<i64> = Vec::with_capacity(num_batches * rows_per_batch);
            let mut expected_urls: Vec<String> = Vec::with_capacity(num_batches * rows_per_batch);

            for b in 0..num_batches {
                let mut ids = Vec::with_capacity(rows_per_batch);
                let mut urls = Vec::with_capacity(rows_per_batch);
                for r in 0..rows_per_batch {
                    let row_id = i64::try_from(b * rows_per_batch + r).expect("row id fits i64");
                    let url = format!(
                        "https://shard-{:02}.wyrd-bulk-test.example.com/v1/catalog/item-{:03}/details?env=prod&batch={b:02}",
                        b % 8,
                        r % 32
                    );
                    ids.push(row_id);
                    urls.push(url.clone());
                    expected_ids.push(row_id);
                    expected_urls.push(url);
                }
                let batch = RecordBatch::try_new(
                    Arc::clone(&input_schema),
                    vec![
                        Arc::new(Int64Array::from(ids)),
                        Arc::new(StringArray::from(urls)),
                    ],
                )
                .expect("valid input batch");
                let reservation = MemoryConsumer::new("test-bulk-batch").register(&memory_pool);
                reservation
                    .try_grow(batch.get_array_memory_size())
                    .expect("reserve batch");
                tx.try_send(ReservedBatch { batch, reservation })
                    .expect("send batch");
            }
            drop(tx);

            let params = BulkWriterParams {
                tenant,
                table_fqn: "bifrost.datasets.urls".to_owned(),
                table_location,
                warehouse_prefix: warehouse.to_owned(),
                definition: Arc::clone(&definition),
                bulk_op_id: Uuid::now_v7(),
                attribution: Attribution::direct(PrincipalId::new(Uuid::now_v7())),
                workload: None,
                request_id: RequestId::now_v7(),
                receipt_micros: 1_750_000_000_000_000,
                roll_target_bytes: roll_target,
                max_open_partitions: 8,
                objects: Arc::clone(&objects),
                runtime: rt.handle().clone(),
                memory_pool: Arc::clone(&memory_pool),
                uploaded_keys: Arc::new(Mutex::new(Vec::new())),
                cancel: CancellationToken::new(),
            };

            let output = run_bulk_writer(rx, params).expect("run_bulk_writer succeeds");
            assert_eq!(
                output.rows_loaded,
                u64::try_from(expected_ids.len()).expect("row count fits u64")
            );
            assert_eq!(
                memory_pool.reserved(),
                0,
                "all batch memory reservations must be released after writer finishes"
            );

            let dir = tempfile::tempdir().expect("tempdir");
            let mut decoded_ids: Vec<i64> = Vec::new();
            let mut decoded_urls: Vec<String> = Vec::new();
            let mut onpair_dict_bytes: Vec<Vec<u8>> = Vec::new();

            for (idx, df) in output.data_files.iter().enumerate() {
                let rel_key = relativize_uri(warehouse, df.file_path()).expect("relativize uri");
                let bytes = rt.block_on(async {
                    objects
                        .get(&object_store::path::Path::from(rel_key.as_str()))
                        .await
                        .expect("get object")
                        .bytes()
                        .await
                        .expect("read bytes")
                });
                let file_path = dir.path().join(format!("out_{idx}.vortex"));
                std::fs::write(&file_path, &bytes).expect("write temp vortex");
                let run = crate::vortex::SealedRun::open(&file_path, tenant).expect("open vortex");

                for onpair in crate::vortex::tests::collect_column_onpair_arrays(&run, "url") {
                    onpair_dict_bytes.push(onpair.dict_bytes().as_slice().to_vec());
                }

                let batches: Vec<RecordBatch> = run
                    .into_batches(None, 4096)
                    .expect("plan batches")
                    .collect::<Result<Vec<_>, _>>()
                    .expect("decode batches");
                for batch in batches {
                    let id_col = batch
                        .column_by_name("id")
                        .expect("id column")
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .expect("id is Int64");
                    let url_col = batch
                        .column_by_name("url")
                        .expect("url column")
                        .as_any()
                        .downcast_ref::<StringArray>()
                        .expect("url is Utf8");
                    for row in 0..batch.num_rows() {
                        decoded_ids.push(id_col.value(row));
                        decoded_urls.push(url_col.value(row).to_owned());
                    }
                }
            }

            assert_eq!(
                decoded_ids, expected_ids,
                "id column must round-trip losslessly"
            );
            assert_eq!(
                decoded_urls, expected_urls,
                "url column must round-trip losslessly"
            );
            assert!(
                !onpair_dict_bytes.is_empty(),
                "url column must emit OnPair-encoded chunks"
            );
            for dict in &onpair_dict_bytes[1..] {
                assert_eq!(
                    dict, &onpair_dict_bytes[0],
                    "all OnPair chunks across batches/files must share byte-identical dict_bytes"
                );
            }
            output.data_files.len()
        };

        // Case 1: Small load (< 32 batches, EOF flush).
        let small_files = run_case(6, 256, 64 * 1024 * 1024);
        assert_eq!(small_files, 1, "small load should produce 1 file");

        // Case 2: Large load (> 32 batches, window flush at 32 + streaming remainder,
        // rolling across >= 2 files to verify shared OnPair fingerprint across files).
        let large_files = run_case(36, 512, 64 * 1024);
        assert!(
            large_files >= 2,
            "large load with small roll target should roll across >= 2 files, got {large_files}"
        );
    }

    /// Verifies that populated pre-training window failure paths — cancellation
    /// (`ShuttingDown`), drain/write error (`ReservedColumn`) with remaining
    /// buffered batches, and tight-pool OOM (`CapacityExceeded`) when opening
    /// the partition sink — each return the expected error and release every
    /// [`MemoryPool`] reservation (`reserved() == 0`).
    ///
    /// # Panics
    ///
    /// Panics if constructing test fixtures or starting the test runtime fails.
    #[test]
    fn pretrain_window_cancel_drain_error_and_oom_release_all_reservations() {
        use arrow::array::{Int64Array, StringArray};
        use datafusion::execution::memory_pool::{GreedyMemoryPool, MemoryConsumer};
        use object_store::memory::InMemory;
        use wyrd_spec::auth::PrincipalId;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test runtime");

        let definition = make_url_table_definition();
        let input_schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("url", DataType::Utf8, true),
        ]));

        let make_valid_batch = |tag: usize, pool: &Arc<dyn MemoryPool>| -> ReservedBatch {
            let ids: Vec<i64> = (0..64)
                .map(|r| i64::try_from(tag * 64 + r).expect("fits i64"))
                .collect();
            let urls: Vec<String> = (0..64)
                .map(|r| format!("https://wyrd.example.com/item/{tag}/{r}"))
                .collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&input_schema),
                vec![
                    Arc::new(Int64Array::from(ids)),
                    Arc::new(StringArray::from(urls)),
                ],
            )
            .expect("valid batch");
            let reservation = MemoryConsumer::new("test-bulk-batch").register(pool);
            reservation
                .try_grow(batch.get_array_memory_size())
                .expect("reserve batch");
            ReservedBatch { batch, reservation }
        };

        let make_params = |pool: &Arc<dyn MemoryPool>, cancel: CancellationToken| {
            let objects: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
            let warehouse = "memory://warehouse";
            BulkWriterParams {
                tenant: DataTenantId::new_v7(),
                table_fqn: "bifrost.datasets.urls".to_owned(),
                table_location: format!("{warehouse}/bifrost/datasets/urls"),
                warehouse_prefix: warehouse.to_owned(),
                definition: Arc::clone(&definition),
                bulk_op_id: Uuid::now_v7(),
                attribution: Attribution::direct(PrincipalId::new(Uuid::now_v7())),
                workload: None,
                request_id: RequestId::now_v7(),
                receipt_micros: 1_750_000_000_000_000,
                roll_target_bytes: 64 * 1024 * 1024,
                max_open_partitions: 8,
                objects,
                runtime: rt.handle().clone(),
                memory_pool: Arc::clone(pool),
                uploaded_keys: Arc::new(Mutex::new(Vec::new())),
                cancel,
            }
        };

        // 1. Populated-window cancellation: buffer 3 batches, then trigger
        // cancel before EOF; writer must return ShuttingDown and leak 0 bytes.
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
            let cancel = CancellationToken::new();
            let (tx, rx) = mpsc::channel::<ReservedBatch>(16);
            for i in 0..3 {
                tx.try_send(make_valid_batch(i, &pool)).expect("send batch");
            }
            let cancel_for_sender = cancel.clone();
            let writer_params = make_params(&pool, cancel);
            let handle = std::thread::spawn(move || run_bulk_writer(rx, writer_params));
            // Wait briefly for the 3 batches to be pulled into pretrain_window,
            // then cancel and close the channel.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while tx.capacity() < 16 && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            cancel_for_sender.cancel();
            drop(tx);
            let err = handle
                .join()
                .expect("writer thread joined")
                .expect_err("cancelled writer must fail");
            assert!(
                matches!(err, BulkIngestError::ShuttingDown),
                "expected ShuttingDown, got {err:?}"
            );
            assert_eq!(
                pool.reserved(),
                0,
                "cancelled populated window must release all reservations"
            );
        }

        // 2. Drain/write error during flush_pretrain_window: batch 0 valid,
        // batch 1 carries a reserved column, batch 2 valid (still inside Drain).
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(64 << 20));
            let (tx, rx) = mpsc::channel::<ReservedBatch>(16);
            tx.try_send(make_valid_batch(0, &pool))
                .expect("send batch 0");

            let bad_schema = Arc::new(Schema::new(vec![
                Field::new("id", DataType::Int64, false),
                Field::new(WYRD_REQUEST_ID, DataType::Utf8, true),
            ]));
            let bad_batch = RecordBatch::try_new(
                bad_schema,
                vec![
                    Arc::new(Int64Array::from(vec![1_i64])),
                    Arc::new(StringArray::from(vec!["spoofed"])),
                ],
            )
            .expect("bad batch");
            let bad_res = MemoryConsumer::new("test-bad-batch").register(&pool);
            bad_res
                .try_grow(bad_batch.get_array_memory_size())
                .expect("reserve bad batch");
            tx.try_send(ReservedBatch {
                batch: bad_batch,
                reservation: bad_res,
            })
            .expect("send bad batch");

            tx.try_send(make_valid_batch(2, &pool))
                .expect("send batch 2");
            drop(tx);

            let err = run_bulk_writer(rx, make_params(&pool, CancellationToken::new()))
                .expect_err("reserved column in window must fail drain");
            assert!(
                matches!(err, BulkIngestError::ReservedColumn { ref column } if column == WYRD_REQUEST_ID),
                "expected ReservedColumn({WYRD_REQUEST_ID}), got {err:?}"
            );
            assert_eq!(
                pool.reserved(),
                0,
                "drain error must release all remaining buffered reservations"
            );
        }

        // 3. Tight-pool OOM: pool fits the 3 small buffered batches (< 64 KiB)
        // but cannot satisfy RemoteObjectSink's multipart buffer reservation.
        {
            let pool: Arc<dyn MemoryPool> = Arc::new(GreedyMemoryPool::new(512 * 1024));
            let (tx, rx) = mpsc::channel::<ReservedBatch>(16);
            for i in 0..3 {
                tx.try_send(make_valid_batch(i, &pool)).expect("send batch");
            }
            drop(tx);

            let err = run_bulk_writer(rx, make_params(&pool, CancellationToken::new()))
                .expect_err("tight pool must fail with CapacityExceeded");
            assert!(
                matches!(err, BulkIngestError::CapacityExceeded { .. }),
                "expected CapacityExceeded, got {err:?}"
            );
            assert_eq!(
                pool.reserved(),
                0,
                "tight-pool OOM must release all buffered reservations"
            );
        }
    }
}
