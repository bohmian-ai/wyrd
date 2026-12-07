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

/// Runs the synchronous bulk-load write pipeline on a blocking thread.
///
/// Consumes batches from `rx`, conforms and stamps each batch, routes rows to
/// per-partition Vortex writers, rolls files sequentially when
/// `writer.estimated_size() >= params.roll_target_bytes`, and seals all open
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
    let mut conform_plan: Option<(arrow::datatypes::SchemaRef, ConformPlan)> = None;
    let shared_onpair_parsers = Arc::new(SharedOnPairParsers::new());
    let mut open_writers: BTreeMap<PhysicalPartition, OpenPartitionWriter> = BTreeMap::new();
    let mut next_ordinals: BTreeMap<PhysicalPartition, u32> = BTreeMap::new();
    let mut data_files: Vec<DataFile> = Vec::new();
    let mut total_rows: u64 = 0;
    let mut total_bytes: u64 = 0;

    while let Some(reserved) = rx.blocking_recv() {
        if params.cancel.is_cancelled() {
            return Err(BulkIngestError::ShuttingDown);
        }
        let batch = reserved.batch;
        if batch.num_rows() == 0 {
            continue;
        }

        reject_caller_reserved_columns(batch.schema().as_ref())?;

        // Build or reuse the schema conformance plan for this batch shape.
        let conformed = match &conform_plan {
            Some((cached_schema, plan)) if cached_schema.as_ref() == batch.schema().as_ref() => {
                plan.apply(&batch)
                    .map_err(|error| map_scribe_error(&params.table_fqn, error))?
            }
            _ => {
                let plan = ConformPlan::build(batch.schema().as_ref(), &params.definition.schema)
                    .map_err(|error| map_scribe_error(&params.table_fqn, error))?;
                let applied = plan
                    .apply(&batch)
                    .map_err(|error| map_scribe_error(&params.table_fqn, error))?;
                conform_plan = Some((batch.schema(), plan));
                applied
            }
        };

        enforce_dynamic_variants(&conformed, &params.definition.schema)
            .map_err(|error| map_scribe_error(&params.table_fqn, error))?;

        let decode_ctx = DecodeContext {
            attribution: StampedAttribution::Frame(params.attribution),
            workload: params.workload.as_ref(),
            card_scope: None,
            dimensions: None,
            expected_schema_fingerprint: None,
            request_id: &params.request_id,
            receipt_micros: params.receipt_micros,
            definition: None,
            registered_schema: Some(&params.definition.schema),
            conform: None,
        };
        let stamped = stamp_correlation_columns(&conformed, &decode_ctx)
            .map_err(|error| map_scribe_error(&params.table_fqn, error))?;
        let stamped =
            crate::tables::stamp_registered_field_ids(&stamped, &params.definition.schema)
                .map_err(|_| BulkIngestError::SchemaMismatch {
                    table: params.table_fqn.clone(),
                })?;

        let slices = split_batch_by_physical_partition(&stamped, &params.definition)?;
        for (partition, slice) in slices {
            if params.cancel.is_cancelled() {
                return Err(BulkIngestError::ShuttingDown);
            }
            if !open_writers.contains_key(&partition) {
                if open_writers.len() >= params.max_open_partitions {
                    return Err(BulkIngestError::CapacityExceeded {
                        detail: format!(
                            "bulk load exceeded maximum open partition writers ({})",
                            params.max_open_partitions
                        ),
                    });
                }
                let ordinal = *next_ordinals.entry(partition.clone()).or_insert(0);
                let opened = open_partition_writer(
                    &params,
                    &partition,
                    ordinal,
                    slice.schema(),
                    &shared_onpair_parsers,
                )?;
                open_writers.insert(partition.clone(), opened);
            }

            let writer_entry = open_writers
                .get_mut(&partition)
                .expect("partition writer was just inserted or existed");
            let slice_rows = u64::try_from(slice.num_rows()).unwrap_or(u64::MAX);
            writer_entry
                .writer
                .write(&slice)
                .map_err(|error| BulkIngestError::Internal {
                    detail: format!("Vortex encode failed for {}: {error}", params.table_fqn),
                })?;
            writer_entry.rows = writer_entry.rows.saturating_add(slice_rows);
            total_rows = total_rows.saturating_add(slice_rows);

            if writer_entry.writer.estimated_size() >= params.roll_target_bytes {
                let finished = open_writers
                    .remove(&partition)
                    .expect("open partition writer exists");
                let next_ord = next_ordinals.entry(partition.clone()).or_insert(0);
                *next_ord = next_ord.saturating_add(1);
                let (data_file, file_size) = seal_partition_writer(&params, &partition, finished)?;
                total_bytes = total_bytes.saturating_add(file_size);
                data_files.push(data_file);
            }
        }
        // `reserved` drops here, immediately returning batch memory to `memory_pool`.
    }

    if params.cancel.is_cancelled() {
        return Err(BulkIngestError::ShuttingDown);
    }

    // Seal all remaining open partition writers at EOF.
    for (partition, open_writer) in open_writers {
        if params.cancel.is_cancelled() {
            return Err(BulkIngestError::ShuttingDown);
        }
        let (data_file, file_size) = seal_partition_writer(&params, &partition, open_writer)?;
        total_bytes = total_bytes.saturating_add(file_size);
        data_files.push(data_file);
    }

    if total_rows == 0 || data_files.is_empty() {
        return Err(BulkIngestError::InvalidStream {
            detail: "Arrow IPC stream contained zero rows".to_owned(),
        });
    }

    Ok(BulkWriteOutput {
        data_files,
        rows_loaded: total_rows,
        bytes_written: total_bytes,
    })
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
}
