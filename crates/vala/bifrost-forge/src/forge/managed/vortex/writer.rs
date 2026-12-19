//! Bifrost Vortex writer factory, Variant layout combination/shredding, and
//! Iceberg [`DataFile`] statistics adapter.

use std::sync::Arc;

use arrow::array::RecordBatch;
use arrow::datatypes::{Schema, SchemaRef};
use iceberg::io::{FileIO, FileRead};
use iceberg::scan::FileScanTask;
use iceberg::spec::DataFile;
use iceberg_compaction_core::CompactionError;
use iceberg_compaction_core::managed::{
    ManagedExecutionContext, RewriteEvent, RewriteFormatWriter, RewriteFormatWriterFactory,
    SealedFormatMetadata, SpillWriteSink,
};
use vortex::file::OpenOptionsSessionExt;
use vortex::io::VortexReadAt;
use wyrd_spec::DataTenantId;

use crate::forge::error::ForgeError;
use bifrost_storage::resources::vortex_runtime::laned_vortex_runtime;
use bifrost_storage::vortex::evidence::iceberg_data_file;
use bifrost_storage::vortex::{
    BULK_ROW_BLOCK_SIZE, BifrostVortexWriter, SharedOnPairParsers, VortexWriterOptions,
    bifrost_session,
};

use super::super::variant_combine::{CombinedVariantLayout, variant_field_paths};
use super::reader::FileIoReadAt;

/// Sub-batch row slice ceiling for small-target tables (`< 1 MiB`) so rolling
/// triggers accurately on small fixtures without overshooting.
const SMALL_TARGET_SUB_BATCH_ROWS: usize = 1_024;

/// Sub-batch row slice ceiling for medium-target tables (`1 MiB..64 MiB`) so
/// one batch never overshoots a multi-megabyte target file size.
const MEDIUM_TARGET_SUB_BATCH_ROWS: usize = 4_096;

/// Small-target threshold (`1 MiB`) below which compact row blocks are used.
const SMALL_TARGET_THRESHOLD_BYTES: u64 = 1024 * 1024;

/// Medium-target threshold (`64 MiB`) below which medium row blocks are used.
const MEDIUM_TARGET_THRESHOLD_BYTES: u64 = 64 * 1024 * 1024;

/// Emits one terminal [`RewriteEvent::Cancelled`] on the attempt ledger and
/// returns [`ForgeError::Shutdown`] when cancellation interrupts Variant
/// preflight before [`iceberg_compaction_core::managed::rewrite::ManagedRewritePipeline::execute`]
/// begins.
fn emit_preflight_cancelled(context: &ManagedExecutionContext) -> ForgeError {
    let ledger = context.ledger();
    let outputs = ledger.outputs();
    ledger.emit(RewriteEvent::Cancelled {
        attempt_id: context.attempt_id(),
        outputs,
    });
    ForgeError::Shutdown
}

/// Computes the combined Variant shredding layout across all source `.vortex`
/// footers when `physical_schema` declares Variant columns.
///
/// Cancellation on `context` is checked before the first source access and
/// raced with every async source I/O step so a cancelled attempt never opens a
/// source footer or hangs on a pending open.
///
/// # Errors
///
/// Returns [`ForgeError::Shutdown`] (after emitting one
/// [`RewriteEvent::Cancelled`]) if `context` is cancelled before or during
/// preflight, or [`ForgeError::Catalog`] if opening source footers or
/// combining Variant layouts fails.
pub(super) async fn combine_source_variant_layout(
    file_io: &FileIO,
    data_files: &[FileScanTask],
    physical_schema: &Schema,
    context: &ManagedExecutionContext,
) -> Result<Arc<CombinedVariantLayout>, ForgeError> {
    if variant_field_paths(physical_schema.fields()).is_empty() {
        return Ok(Arc::new(CombinedVariantLayout::default()));
    }
    let cancel = context.cancellation();
    if cancel.is_cancelled() {
        return Err(emit_preflight_cancelled(context));
    }

    let session = bifrost_session(laned_vortex_runtime());
    let mut opened = Vec::with_capacity(data_files.len());
    for task in data_files {
        if cancel.is_cancelled() {
            return Err(emit_preflight_cancelled(context));
        }
        let input = file_io
            .new_input(&task.data_file_path)
            .map_err(ForgeError::Catalog)?;
        let file_size = if task.length > 0 {
            task.length
        } else {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(emit_preflight_cancelled(context)),
                meta = input.metadata() => meta.map_err(ForgeError::Catalog)?.size,
            }
        };
        let reader: Arc<dyn FileRead> = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(emit_preflight_cancelled(context)),
            res = input.reader() => Arc::from(res.map_err(ForgeError::Catalog)?),
        };
        let read_at: Arc<dyn VortexReadAt> = Arc::new(FileIoReadAt {
            reader,
            size: file_size,
            uri: Arc::from(task.data_file_path.as_str()),
        });
        let vxf = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(emit_preflight_cancelled(context)),
            res = session
                .open_options()
                .with_file_size(file_size)
                .include_metadata()
                .open_read(read_at) => res.map_err(|error| {
                ForgeError::Catalog(iceberg::Error::new(
                    iceberg::ErrorKind::Unexpected,
                    format!("open source Vortex footer for Variant layout combine: {error}"),
                ))
            })?,
        };
        opened.push(vxf);
    }

    let combined = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(emit_preflight_cancelled(context)),
        res = CombinedVariantLayout::combine_vortex_sources(
            physical_schema,
            &opened,
            &session,
            &bifrost_storage::parquet::BIFROST_VARIANT_SHREDDING,
        ) => res.map_err(|error| {
            ForgeError::Catalog(iceberg::Error::new(
                iceberg::ErrorKind::Unexpected,
                format!("combine Forge Vortex source Variant layouts: {error}"),
            ))
        })?,
    };
    Ok(Arc::new(combined))
}

/// Selects the Vortex row-block size override for `row_group_target_bytes` and
/// `target_file_size_bytes`.
pub(super) fn select_row_block_size(
    row_group_target_bytes: u64,
    target_file_size_bytes: u64,
) -> Option<usize> {
    if row_group_target_bytes < SMALL_TARGET_THRESHOLD_BYTES
        || target_file_size_bytes < SMALL_TARGET_THRESHOLD_BYTES
    {
        Some(SMALL_TARGET_SUB_BATCH_ROWS)
    } else if target_file_size_bytes < MEDIUM_TARGET_THRESHOLD_BYTES {
        Some(MEDIUM_TARGET_SUB_BATCH_ROWS)
    } else {
        None
    }
}

/// Bifrost Vortex implementation of [`RewriteFormatWriterFactory`].
///
/// Shares one [`CombinedVariantLayout`] and [`SharedOnPairParsers`] pool across
/// every rolling output opened for a single compaction plan so Variant
/// shredding stays uniform across outputs and on-pair parser tables are not
/// rebuilt per file.
pub(super) struct VortexFormatWriterFactory {
    /// Authenticated tenant sealed into every finished output file.
    tenant: DataTenantId,
    /// Table time-axis column name forwarded to [`VortexWriterOptions`].
    time_column: String,
    /// Resolved sort-key column names forwarded to [`VortexWriterOptions`].
    sort_keys: Vec<String>,
    /// Bloom-indexed column names forwarded to [`VortexWriterOptions`].
    bloom_columns: Vec<String>,
    /// Optional row-block size override derived from the table's target sizes.
    row_block_size: Option<usize>,
    /// Combined Variant shredding schema computed once for the plan.
    variant_layout: Arc<CombinedVariantLayout>,
    /// Reusable on-pair parser cache shared across writers opened by this factory.
    shared_onpair_parsers: Arc<SharedOnPairParsers>,
}

impl VortexFormatWriterFactory {
    /// Creates a writer factory configured for one Forge Vortex compaction plan.
    pub(super) fn new(
        tenant: DataTenantId,
        time_column: String,
        sort_keys: Vec<String>,
        bloom_columns: Vec<String>,
        row_block_size: Option<usize>,
        variant_layout: Arc<CombinedVariantLayout>,
    ) -> Self {
        Self {
            tenant,
            time_column,
            sort_keys,
            bloom_columns,
            row_block_size,
            variant_layout,
            shared_onpair_parsers: Arc::new(SharedOnPairParsers::new()),
        }
    }
}

impl RewriteFormatWriterFactory for VortexFormatWriterFactory {
    fn prepare_batch(&self, batch: RecordBatch) -> Result<RecordBatch, CompactionError> {
        if self.variant_layout.is_unshredded() {
            return Ok(batch);
        }
        self.variant_layout.shred(&batch).map_err(|error| {
            CompactionError::Execution(format!("shred Forge Vortex variant batch: {error}"))
        })
    }

    fn open_writer(
        &self,
        sink: SpillWriteSink,
        physical_schema: &SchemaRef,
        output_path: &str,
    ) -> Result<Box<dyn RewriteFormatWriter>, CompactionError> {
        let options = VortexWriterOptions {
            time_column: Some(&self.time_column),
            sort_keys: &self.sort_keys,
            bloom_columns: &self.bloom_columns,
            row_block_size: self.row_block_size.or(Some(BULK_ROW_BLOCK_SIZE)),
            compression_preset: None,
            parallel_encode: true,
            shared_onpair_parsers: Some(Arc::clone(&self.shared_onpair_parsers)),
            two_layer_compact: true,
        };
        let writer =
            BifrostVortexWriter::try_new_with_options(sink, physical_schema, output_path, options)
                .map_err(|error| {
                    CompactionError::Execution(format!("open BifrostVortexWriter: {error}"))
                })?;
        Ok(Box::new(VortexFormatWriter {
            writer,
            tenant: self.tenant,
        }))
    }
}

/// Streaming [`BifrostVortexWriter`] adapter implementing [`RewriteFormatWriter`].
///
/// Owns one open Vortex spill sink until [`RewriteFormatWriter::finish`] seals
/// the file with `tenant` and hands back the closed sink and footer metadata.
struct VortexFormatWriter {
    /// Active Vortex encoder writing into the managed spill sink.
    writer: BifrostVortexWriter<SpillWriteSink>,
    /// Authenticated tenant embedded into the sealed Vortex footer.
    tenant: DataTenantId,
}

impl RewriteFormatWriter for VortexFormatWriter {
    fn write_batch(&mut self, batch: &RecordBatch) -> Result<(), CompactionError> {
        self.writer
            .write(batch)
            .map_err(|error| CompactionError::Execution(format!("write Vortex batch: {error}")))
    }

    fn estimated_size(&self) -> u64 {
        self.writer.estimated_size()
    }

    fn finish(
        self: Box<Self>,
    ) -> Result<(SpillWriteSink, Box<dyn SealedFormatMetadata>), CompactionError> {
        let (summary, _seal, sink) = self.writer.finish(self.tenant, None).map_err(|error| {
            CompactionError::Execution(format!("finish BifrostVortexWriter: {error}"))
        })?;
        Ok((
            sink,
            Box::new(SealedVortexMetadata {
                footer: summary.footer().clone(),
            }),
        ))
    }
}

/// Sealed Vortex footer statistics adapter implementing [`SealedFormatMetadata`].
///
/// Retains the finished [`vortex::file::Footer`] so the compaction core can
/// materialize Iceberg [`DataFile`] statistics and record Variant residual
/// telemetry once the object upload finishes.
struct SealedVortexMetadata {
    /// Sealed footer produced by [`BifrostVortexWriter::finish`].
    footer: vortex::file::Footer,
}

impl SealedFormatMetadata for SealedVortexMetadata {
    fn into_base_data_file(
        self: Box<Self>,
        target_schema: &Schema,
        output_path: &str,
        uploaded_bytes: u64,
    ) -> Result<DataFile, CompactionError> {
        let base_df = iceberg_data_file(target_schema, &self.footer, output_path, uploaded_bytes)
            .map_err(|error| {
            CompactionError::Execution(format!("build Vortex Iceberg DataFile: {error}"))
        })?;
        bifrost_storage::parquet::variant_residual::VariantWriter::Forge.record(
            bifrost_storage::vortex::evidence::variant_residual_share(&self.footer),
        );
        Ok(base_df)
    }
}
