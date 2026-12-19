//! Tenant-verified Vortex input reader implementing [`RewriteFormatReader`].

use std::sync::Arc;

use arrow::array::{AsArray as _, RecordBatch};
use arrow::datatypes::SchemaRef;
use async_trait::async_trait;
use futures_util::future::BoxFuture;
use futures_util::{FutureExt as _, StreamExt as _};
use iceberg::io::{FileIO, FileRead};
use iceberg_compaction_core::CompactionError;
use iceberg_compaction_core::managed::{OpenedFormatInput, RewriteFormatReader};
use vortex::array::VortexSessionExecute as _;
use vortex::array::buffer::BufferHandle;
use vortex::arrow::ExecuteArrowExt as _;
use vortex::buffer::{Alignment, ByteBuffer};
use vortex::error::{VortexError, VortexResult};
use vortex::file::OpenOptionsSessionExt;
use vortex::io::{CoalesceConfig, VortexReadAt};
use vortex::layout::scan::scan_builder::ScanBuilder;
use wyrd_spec::DataTenantId;

use bifrost_storage::resources::vortex_runtime::laned_vortex_runtime;
use bifrost_storage::vortex::{VortexSeal, bifrost_session, storage_schema};

/// Ranged [`VortexReadAt`] adapter over an Iceberg [`FileRead`] handle.
pub(super) struct FileIoReadAt {
    /// Underlying Iceberg ranged reader.
    pub(super) reader: Arc<dyn FileRead>,
    /// Total object size in bytes.
    pub(super) size: u64,
    /// Object URI for Vortex diagnostics.
    pub(super) uri: Arc<str>,
}

impl VortexReadAt for FileIoReadAt {
    fn uri(&self) -> Option<&Arc<str>> {
        Some(&self.uri)
    }

    fn coalesce_config(&self) -> Option<CoalesceConfig> {
        None
    }

    fn concurrency(&self) -> usize {
        4
    }

    fn size(&self) -> BoxFuture<'static, VortexResult<u64>> {
        std::future::ready(Ok(self.size)).boxed()
    }

    fn read_at(
        &self,
        offset: u64,
        length: usize,
        alignment: Alignment,
    ) -> BoxFuture<'static, VortexResult<BufferHandle>> {
        let reader = Arc::clone(&self.reader);
        let end = offset.saturating_add(length as u64);
        async move {
            let bytes = reader
                .read(offset..end)
                .await
                .map_err(VortexError::external)?;
            Ok(BufferHandle::new_host(
                ByteBuffer::from(bytes).aligned(alignment),
            ))
        }
        .boxed()
    }
}

/// Tenant-verified Bifrost Vortex implementation of [`RewriteFormatReader`].
pub(super) struct VortexFormatReader {
    /// Table `FileIO` used to open each input `.vortex` object.
    file_io: FileIO,
    /// Authenticated tenant every input seal must prove.
    tenant: DataTenantId,
}

impl VortexFormatReader {
    /// Creates a tenant-scoped Vortex reader over `file_io`.
    pub(super) fn new(file_io: FileIO, tenant: DataTenantId) -> Self {
        Self { file_io, tenant }
    }
}

#[async_trait]
impl RewriteFormatReader for VortexFormatReader {
    fn physical_schema(&self, target_arrow_schema: &SchemaRef) -> SchemaRef {
        storage_schema(target_arrow_schema)
    }

    async fn open_input(
        &self,
        path: &str,
        size: u64,
        ordered: bool,
    ) -> Result<OpenedFormatInput, CompactionError> {
        let input = self.file_io.new_input(path)?;
        let file_size = if size > 0 {
            size
        } else {
            input.metadata().await?.size
        };
        let reader: Arc<dyn FileRead> = Arc::from(input.reader().await?);
        let read_at: Arc<dyn VortexReadAt> = Arc::new(FileIoReadAt {
            reader,
            size: file_size,
            uri: Arc::from(path),
        });

        let session = bifrost_session(laned_vortex_runtime());
        let vxf = session
            .open_options()
            .with_file_size(file_size)
            .include_metadata()
            .open_read(read_at)
            .await
            .map_err(|error| {
                CompactionError::Execution(format!("open Vortex input {path}: {error}"))
            })?;

        let sealed_schema = VortexSeal::read_schema(&vxf, self.tenant).map_err(|error| {
            CompactionError::Execution(format!("verify Vortex tenant seal for {path}: {error}"))
        })?;
        let sealed_physical = storage_schema(&sealed_schema);

        if vxf.row_count() == 0 {
            return Ok(OpenedFormatInput {
                schema: sealed_physical,
                batches: futures_util::stream::empty().boxed(),
            });
        }

        let layout_reader = vxf.layout_reader().map_err(|error| {
            CompactionError::Execution(format!("open Vortex layout reader for {path}: {error}"))
        })?;
        let arrow_session = session.clone();
        let stream_schema = Arc::clone(&sealed_physical);
        let batches = ScanBuilder::new(session, layout_reader)
            .with_ordered(ordered)
            .into_array_stream()
            .map_err(|error| {
                CompactionError::Execution(format!("build Vortex scan stream for {path}: {error}"))
            })?
            .map(move |chunk| {
                let array = chunk.map_err(|error| {
                    CompactionError::Execution(format!("decode Vortex chunk: {error}"))
                })?;
                vortex_array_to_batch(array, &stream_schema, &arrow_session)
            })
            .boxed();

        Ok(OpenedFormatInput {
            schema: sealed_physical,
            batches,
        })
    }
}

/// Converts a decoded Vortex struct array into an Arrow [`RecordBatch`] matching
/// `sealed_schema`.
///
/// # Errors
///
/// Returns [`CompactionError::Execution`] or [`CompactionError::DataFusion`]
/// when Arrow conversion or `RecordBatch` construction fails.
pub(super) fn vortex_array_to_batch(
    array: vortex::array::ArrayRef,
    sealed_schema: &SchemaRef,
    session: &vortex::session::VortexSession,
) -> Result<RecordBatch, CompactionError> {
    let struct_field =
        arrow::datatypes::Field::new_struct("", sealed_schema.fields().clone(), false);
    let mut ctx = session.create_execution_ctx();
    let arrow_array = array
        .execute_arrow(Some(&struct_field), &mut ctx)
        .map_err(|error| {
            CompactionError::Execution(format!("convert Vortex array to Arrow: {error}"))
        })?;
    let struct_array = arrow_array.as_struct();
    RecordBatch::try_new(Arc::clone(sealed_schema), struct_array.columns().to_vec())
        .map_err(|error| CompactionError::Execution(format!("build Vortex RecordBatch: {error}")))
}
