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
    RewriteFormatWriter, RewriteFormatWriterFactory, SealedFormatMetadata, SpillWriteSink,
};
use vortex::file::OpenOptionsSessionExt;
use vortex::io::VortexReadAt;
use wyrd_spec::DataTenantId;

use crate::forge::error::ForgeError;
use crate::oracle::telemetry::laned_vortex_runtime;
use crate::vortex::evidence::iceberg_data_file;
use crate::vortex::{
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

/// Computes the combined Variant shredding layout across all source `.vortex`
/// footers when `physical_schema` declares Variant columns.
///
/// # Errors
///
/// Returns [`ForgeError::Catalog`] if opening source footers or combining
/// Variant layouts fails.
pub(super) async fn combine_source_variant_layout(
    file_io: &FileIO,
    data_files: &[FileScanTask],
    physical_schema: &Schema,
) -> Result<Arc<CombinedVariantLayout>, ForgeError> {
    if variant_field_paths(physical_schema.fields()).is_empty() {
        return Ok(Arc::new(CombinedVariantLayout::default()));
    }

    let session = bifrost_session(laned_vortex_runtime());
    let mut opened = Vec::with_capacity(data_files.len());
    for task in data_files {
        let input = file_io
            .new_input(&task.data_file_path)
            .map_err(ForgeError::Catalog)?;
        let file_size = if task.length > 0 {
            task.length
        } else {
            input.metadata().await.map_err(ForgeError::Catalog)?.size
        };
        let reader: Arc<dyn FileRead> =
            Arc::from(input.reader().await.map_err(ForgeError::Catalog)?);
        let read_at: Arc<dyn VortexReadAt> = Arc::new(FileIoReadAt {
            reader,
            size: file_size,
            uri: Arc::from(task.data_file_path.as_str()),
        });
        let vxf = session
            .open_options()
            .with_file_size(file_size)
            .include_metadata()
            .open_read(read_at)
            .await
            .map_err(|error| {
                ForgeError::Catalog(iceberg::Error::new(
                    iceberg::ErrorKind::Unexpected,
                    format!("open source Vortex footer for Variant layout combine: {error}"),
                ))
            })?;
        opened.push(vxf);
    }

    let combined = CombinedVariantLayout::combine_vortex_sources(
        physical_schema,
        &opened,
        &session,
        &crate::parquet::BIFROST_VARIANT_SHREDDING,
    )
    .await
    .map_err(|error| {
        ForgeError::Catalog(iceberg::Error::new(
            iceberg::ErrorKind::Unexpected,
            format!("combine Forge Vortex source Variant layouts: {error}"),
        ))
    })?;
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
pub(super) struct VortexFormatWriterFactory {
    tenant: DataTenantId,
    time_column: String,
    sort_keys: Vec<String>,
    bloom_columns: Vec<String>,
    row_block_size: Option<usize>,
    variant_layout: Arc<CombinedVariantLayout>,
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
struct VortexFormatWriter {
    writer: BifrostVortexWriter<SpillWriteSink>,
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
struct SealedVortexMetadata {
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
        crate::parquet::variant_residual::VariantWriter::Forge.record(
            crate::vortex::evidence::variant_residual_share(&self.footer),
        );
        Ok(base_df)
    }
}
