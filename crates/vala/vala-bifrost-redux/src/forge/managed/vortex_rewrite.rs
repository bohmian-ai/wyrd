//! Streaming Vortex merge-sort rewrite for Forge managed compaction.
//!
//! `iceberg-compaction-core` reads and writes Parquet exclusively. When a
//! planned compaction group consists of Vortex data files (with no delete
//! files), this module streams every input object through `table.file_io()`
//! with tenant-seal verification, sorts globally by the table's default
//! Iceberg sort order through `DataFusion`'s `SortExec` under the attempt's
//! governed [`ManagedExecutionContext`] runtime (sharing Forge's memory pool
//! and `forge-spill` disk manager), and writes rolling target-sized `.vortex`
//! outputs through [`BifrostVortexWriter`] using the exact
//! [`super::identity::ForgeOutputIdentity`] path grammar.

use std::collections::HashMap;
use std::fmt;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use arrow::array::{ArrayRef, AsArray as _, RecordBatch, new_null_array};
use arrow::compute::SortOptions;
use arrow::datatypes::{Schema, SchemaRef};
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::execution::TaskContext;
use datafusion::physical_expr::{
    EquivalenceProperties, LexOrdering, PhysicalExpr, PhysicalSortExpr,
};
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    SendableRecordBatchStream,
};
use datafusion::prelude::{SessionConfig, SessionContext};
use futures_util::future::BoxFuture;
use futures_util::{FutureExt as _, StreamExt as _, TryStreamExt as _};
use iceberg::io::FileRead;
use iceberg::spec::{DataFile, DataFileBuilder, SortDirection, Struct};
use iceberg::table::Table;
use iceberg::writer::file_writer::variant_shredding::{VariantLayout, VariantSampler};
use iceberg_compaction_core::compaction::CompactionPlan;
use iceberg_compaction_core::managed::{
    ManagedExecutionContext, OutputIdentity, RewriteEvent, RewriteObserver,
};
use uuid::Uuid;
use vortex::array::VortexSessionExecute as _;
use vortex::array::buffer::BufferHandle;
use vortex::arrow::ExecuteArrowExt as _;
use vortex::buffer::{Alignment, ByteBuffer};
use vortex::error::{VortexError, VortexResult};
use vortex::file::OpenOptionsSessionExt;
use vortex::io::{CoalesceConfig, VortexReadAt};
use vortex::layout::scan::scan_builder::ScanBuilder;
use wyrd_spec::DataTenantId;

use crate::forge::error::ForgeError;
use crate::oracle::telemetry::laned_vortex_runtime;
use crate::tables::fields::PARQUET_FIELD_ID;
use crate::vortex::evidence::iceberg_data_file;
use crate::vortex::{
    BifrostVortexWriter, VortexSeal, VortexWriterOptions, bifrost_session, storage_schema,
};

use super::observer::ForgeRewriteObserver;
use super::policy::ForgeTablePolicy;

/// Returns whether every data file in `plan` is a Vortex object and no delete
/// files are attached, so [`rewrite_vortex_plan`] owns the rewrite.
pub(super) fn is_vortex_plan(plan: &CompactionPlan) -> bool {
    !plan.file_group.data_files.is_empty()
        && plan
            .file_group
            .data_files
            .iter()
            .all(|task| task.data_file_path.ends_with(".vortex"))
        && plan.file_group.position_delete_files.is_empty()
        && plan.file_group.equality_delete_files.is_empty()
}

/// Parameters for one streaming Vortex compaction rewrite.
pub(super) struct VortexRewriteParams<'a> {
    /// The compaction plan naming the input Vortex files.
    pub(super) plan: &'a CompactionPlan,
    /// Target Iceberg table.
    pub(super) table: &'a Table,
    /// Resolved table geometry and target file size.
    pub(super) policy: &'a ForgeTablePolicy,
    /// Authenticated tenant every input seal must prove and every output carries.
    pub(super) tenant: DataTenantId,
    /// Attempt identity embedded in every produced object path.
    pub(super) attempt_id: Uuid,
    /// Attempt-shared observer accumulating possibly-produced outputs.
    pub(super) observer: &'a ForgeRewriteObserver,
    /// Governed execution context owning cancellation, memory pool, and spill.
    pub(super) context: &'a ManagedExecutionContext,
    /// Local spill directory for staging output `.vortex` files before upload.
    pub(super) spill_root: &'a Path,
    /// Table time-axis column name.
    pub(super) time_column: &'a str,
    /// Table Bloom-indexed column names.
    pub(super) bloom_columns: &'a [String],
}

/// Executes one Vortex compaction plan by streaming input files through
/// tenant-verified Vortex reads, globally sorting by the table's default
/// Iceberg sort order under Forge's governed `DataFusion` runtime, and writing
/// rolling target-sized `.vortex` outputs.
///
/// # Errors
///
/// Returns [`ForgeError::Shutdown`] when cancelled, [`ForgeError::Catalog`]
/// when reading, sorting, sealing, or uploading fails, or
/// [`ForgeError::InvalidConfig`] when the table schema or sort order cannot be
/// resolved.
pub(super) async fn rewrite_vortex_plan(
    params: VortexRewriteParams<'_>,
) -> Result<Vec<DataFile>, ForgeError> {
    if params.context.is_cancelled() {
        return Err(ForgeError::Shutdown);
    }

    let current_schema = params.table.metadata().current_schema();
    let target_schema = Arc::new(
        iceberg::arrow::schema_to_arrow_schema(current_schema).map_err(ForgeError::Catalog)?,
    );
    let physical_schema = storage_schema(&target_schema);

    let (sort_exprs, sort_key_names) = resolve_sort_order(params.table, &physical_schema);

    let input_paths: Vec<(String, u64)> = params
        .plan
        .file_group
        .data_files
        .iter()
        .map(|task| (task.data_file_path.clone(), task.length))
        .collect();

    let partition_struct = params
        .plan
        .file_group
        .data_files
        .first()
        .and_then(|task| task.partition.clone())
        .unwrap_or_else(Struct::empty);
    let partition_path = format_partition_path(params.table, &partition_struct);

    let session_config = SessionConfig::new().with_target_partitions(1);
    let session_ctx =
        SessionContext::new_with_config_rt(session_config, params.context.runtime_env());

    let scan: Arc<dyn ExecutionPlan> = Arc::new(VortexInputsExec::new(
        Arc::clone(&physical_schema),
        params.table.file_io().clone(),
        input_paths,
        params.tenant,
        params.context.cancellation().clone(),
    ));

    let root_plan: Arc<dyn ExecutionPlan> = if let Some(ordering) = LexOrdering::new(sort_exprs) {
        Arc::new(SortExec::new(ordering, scan))
    } else {
        scan
    };

    let mut stream = root_plan
        .execute(0, session_ctx.task_ctx())
        .map_err(|error| {
            catalog_unexpected(format!("Forge Vortex sort execute failed: {error}"))
        })?;

    let writer_uuid = Uuid::new_v4();
    let (batch_tx, mut batch_rx) = tokio::sync::mpsc::channel::<RecordBatch>(4);
    let (sealed_tx, mut sealed_rx) =
        tokio::sync::mpsc::channel::<Result<SealedVortexTemp, ForgeError>>(2);

    let writer_spill_root = params.spill_root.to_path_buf();
    let writer_physical_schema = Arc::clone(&physical_schema);
    let writer_data_location = params.policy.data_location.clone();
    let writer_partition_path = partition_path.clone();
    let writer_attempt_id = params.attempt_id;
    let writer_target_bytes = params.policy.target_file_size_bytes;
    let writer_row_block_size =
        (params.policy.row_group_target_bytes < 1024 * 1024).then_some(1_024);
    let writer_time_column = params.time_column.to_owned();
    let writer_sort_keys = sort_key_names.clone();
    let writer_bloom_columns = params.bloom_columns.to_vec();
    let writer_tenant = params.tenant;

    // Run synchronous Vortex encoding on a blocking thread so `BifrostVortexWriter` never
    // crosses an `.await` boundary and never stalls the Tokio runtime.
    let writer_task = tokio::task::spawn_blocking(move || {
        let mut writer_ordinal: u64 = 0;
        let mut open_writer: Option<OpenVortexOutput> = None;
        let needs_variant_shredding = !VariantSampler::new(
            &writer_physical_schema,
            crate::parquet::BIFROST_VARIANT_SHREDDING,
            0,
            &[],
        )
        .is_inert();
        let mut variant_layout: Option<VariantLayout> = None;

        let seal_one = |open: OpenVortexOutput| -> Result<SealedVortexTemp, ForgeError> {
            let OpenVortexOutput {
                output_path,
                logical_ordinal,
                temp_path,
                writer,
                ..
            } = open;
            let (summary, _seal, mut file) =
                writer.finish(writer_tenant, None).map_err(|error| {
                    catalog_unexpected(format!("finish BifrostVortexWriter: {error}"))
                })?;
            file.flush()
                .map_err(|error| catalog_unexpected(format!("flush Vortex temp file: {error}")))?;
            drop(file);
            Ok(SealedVortexTemp {
                output_path,
                logical_ordinal,
                temp_path,
                footer: summary.footer().clone(),
            })
        };

        while let Some(batch) = batch_rx.blocking_recv() {
            if needs_variant_shredding && variant_layout.is_none() {
                let mut sampler = VariantSampler::new(
                    &writer_physical_schema,
                    crate::parquet::BIFROST_VARIANT_SHREDDING,
                    writer_uuid.as_u64_pair().0,
                    &[batch.num_rows()],
                );
                let strata = vec![0_usize; batch.num_rows()];
                if let Err(error) = sampler.offer(&batch, &strata, 0) {
                    let _ = sealed_tx.blocking_send(Err(catalog_unexpected(format!(
                        "sample Forge Vortex variant layout: {error}"
                    ))));
                    return;
                }
                variant_layout = Some(sampler.layout());
            }

            // Slice large sorted batches into bounded sub-batches so a single batch never
            // overshoots `writer_target_bytes` on small-target tables.
            let sub_rows = 1_024_usize;
            let mut offset = 0_usize;
            while offset < batch.num_rows() {
                let len = (batch.num_rows() - offset).min(sub_rows);
                let raw_slice = if offset == 0 && len == batch.num_rows() {
                    batch.clone()
                } else {
                    batch.slice(offset, len)
                };
                offset += len;

                let slice = match &variant_layout {
                    Some(layout) => match layout.shred(&raw_slice) {
                        Ok(shredded) => shredded,
                        Err(error) => {
                            let _ = sealed_tx.blocking_send(Err(catalog_unexpected(format!(
                                "shred Forge Vortex variant batch: {error}"
                            ))));
                            return;
                        }
                    },
                    None => raw_slice,
                };
                let slice_schema = slice.schema();

                let slice_bytes = slice.get_array_memory_size() as u64;
                // Roll before adding `slice` when the open file would approach the soft target
                // (leaving headroom for Vortex footer/metadata bytes).
                let soft_limit = writer_target_bytes.saturating_mul(85) / 100;
                if let Some(existing) = open_writer.as_ref()
                    && existing.estimated_bytes() > 0
                    && existing.estimated_bytes().saturating_add(slice_bytes) > soft_limit
                {
                    let finished = open_writer.take().expect("writer is open");
                    let sealed = seal_one(finished);
                    let is_err = sealed.is_err();
                    if sealed_tx.blocking_send(sealed).is_err() || is_err {
                        return;
                    }
                }
                let writer_state = if let Some(existing) = open_writer.as_mut() {
                    existing
                } else {
                    let output_path = build_output_path(
                        &writer_data_location,
                        writer_partition_path.as_deref(),
                        writer_attempt_id,
                        writer_ordinal,
                        writer_uuid,
                    );
                    let opened = match OpenVortexOutput::try_new(
                        &writer_spill_root,
                        &slice_schema,
                        output_path,
                        writer_ordinal,
                        VortexWriterOptions {
                            time_column: Some(&writer_time_column),
                            sort_keys: &writer_sort_keys,
                            bloom_columns: &writer_bloom_columns,
                            row_block_size: writer_row_block_size,
                            compression_preset: None,
                        },
                    ) {
                        Ok(opened) => opened,
                        Err(error) => {
                            let _ = sealed_tx.blocking_send(Err(error));
                            return;
                        }
                    };
                    writer_ordinal += 1;
                    open_writer.insert(opened)
                };
                if let Err(error) = writer_state.write_batch(&slice) {
                    let _ = sealed_tx.blocking_send(Err(error));
                    return;
                }
            }
        }

        if let Some(finished) = open_writer.take() {
            let _ = sealed_tx.blocking_send(seal_one(finished));
        }
    });

    let mut output_files = Vec::new();
    let mut stream_err: Option<ForgeError> = None;

    // Pump sorted batches into the blocking Vortex encoder while draining any rolled files.
    while let Some(batch_result) = stream.next().await {
        if params.context.is_cancelled() {
            drop(batch_tx);
            let _ = writer_task.await;
            return Err(ForgeError::Shutdown);
        }
        let batch = match batch_result {
            Ok(batch) => batch,
            Err(error) => {
                stream_err = Some(catalog_unexpected(format!(
                    "Forge Vortex sort stream failed: {error}"
                )));
                break;
            }
        };
        if batch.num_rows() == 0 {
            continue;
        }
        while let Ok(sealed) = sealed_rx.try_recv() {
            let sealed = sealed?;
            let data_file =
                upload_sealed_vortex(sealed, &params, &target_schema, &partition_struct).await?;
            output_files.push(data_file);
        }
        if batch_tx.send(batch).await.is_err() {
            break;
        }
    }
    drop(batch_tx);

    while let Some(sealed) = sealed_rx.recv().await {
        if params.context.is_cancelled() {
            let _ = writer_task.await;
            return Err(ForgeError::Shutdown);
        }
        let sealed = sealed?;
        let data_file =
            upload_sealed_vortex(sealed, &params, &target_schema, &partition_struct).await?;
        output_files.push(data_file);
    }

    writer_task.await.map_err(|error| {
        catalog_unexpected(format!("Forge Vortex writer task panicked: {error}"))
    })?;

    if let Some(error) = stream_err {
        return Err(error);
    }

    Ok(output_files)
}

/// One sealed `.vortex` temp file ready to be uploaded and turned into a [`DataFile`].
struct SealedVortexTemp {
    output_path: String,
    logical_ordinal: u64,
    temp_path: std::path::PathBuf,
    footer: vortex::file::Footer,
}

/// One open rolling `.vortex` output backed by a temp file in `spill_root`.
struct OpenVortexOutput {
    output_path: String,
    logical_ordinal: u64,
    temp_path: std::path::PathBuf,
    writer: BifrostVortexWriter<std::fs::File>,
    estimated_bytes: u64,
}

impl OpenVortexOutput {
    fn try_new(
        spill_root: &Path,
        physical_schema: &SchemaRef,
        output_path: String,
        logical_ordinal: u64,
        options: VortexWriterOptions<'_>,
    ) -> Result<Self, ForgeError> {
        let temp = tempfile::NamedTempFile::new_in(spill_root).map_err(|error| {
            catalog_unexpected(format!("create Forge Vortex temp file: {error}"))
        })?;
        let (file, temp_path) = temp.keep().map_err(|error| {
            catalog_unexpected(format!("persist Forge Vortex temp file: {error}"))
        })?;
        let writer =
            BifrostVortexWriter::try_new_with_options(file, physical_schema, &output_path, options)
                .map_err(|error| {
                    catalog_unexpected(format!("open BifrostVortexWriter: {error}"))
                })?;
        Ok(Self {
            output_path,
            logical_ordinal,
            temp_path,
            writer,
            estimated_bytes: 0,
        })
    }

    fn write_batch(&mut self, batch: &RecordBatch) -> Result<(), ForgeError> {
        self.estimated_bytes = self
            .estimated_bytes
            .saturating_add(batch.get_array_memory_size() as u64);
        self.writer
            .write(batch)
            .map_err(|error| catalog_unexpected(format!("write Vortex batch: {error}")))
    }

    fn estimated_bytes(&self) -> u64 {
        self.estimated_bytes
    }
}

/// Uploads one sealed `.vortex` temp file to `table.file_io()`, notifies
/// `observer`, and constructs the Iceberg [`DataFile`].
async fn upload_sealed_vortex(
    sealed: SealedVortexTemp,
    params: &VortexRewriteParams<'_>,
    target_schema: &Schema,
    partition_struct: &Struct,
) -> Result<DataFile, ForgeError> {
    let SealedVortexTemp {
        output_path,
        logical_ordinal,
        temp_path,
        footer,
    } = sealed;

    let bytes = tokio::fs::read(&temp_path)
        .await
        .map_err(|error| catalog_unexpected(format!("read sealed Vortex temp file: {error}")))?;
    let _ = tokio::fs::remove_file(&temp_path).await;
    let file_size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);

    // Record OutputOpened before touching object storage so an interrupted upload is reclaimable.
    params.observer.on_event(RewriteEvent::OutputOpened {
        attempt_id: iceberg_compaction_core::managed::AttemptId::from_uuid(params.attempt_id),
        logical_ordinal,
        path: output_path.clone(),
    });

    let output = params
        .table
        .file_io()
        .new_output(&output_path)
        .map_err(ForgeError::Catalog)?;
    output
        .write(bytes.into())
        .await
        .map_err(ForgeError::Catalog)?;

    params.observer.on_event(RewriteEvent::Succeeded {
        attempt_id: iceberg_compaction_core::managed::AttemptId::from_uuid(params.attempt_id),
        output_bytes: file_size,
        outputs: vec![OutputIdentity {
            logical_ordinal,
            path: output_path.clone(),
            settled: true,
        }],
    });

    let base_df = iceberg_data_file(target_schema, &footer, &output_path, file_size)
        .map_err(|error| catalog_unexpected(format!("build Vortex Iceberg DataFile: {error}")))?;

    let mut builder = DataFileBuilder::default();
    builder
        .content(base_df.content_type())
        .file_path(base_df.file_path().to_owned())
        .file_format(base_df.file_format())
        .partition(partition_struct.clone())
        .record_count(base_df.record_count())
        .file_size_in_bytes(base_df.file_size_in_bytes())
        .column_sizes(base_df.column_sizes().clone())
        .value_counts(base_df.value_counts().clone())
        .null_value_counts(base_df.null_value_counts().clone())
        .lower_bounds(base_df.lower_bounds().clone())
        .upper_bounds(base_df.upper_bounds().clone())
        .split_offsets(None)
        .partition_spec_id(params.policy.partition_spec_id)
        .sort_order_id(params.policy.sort_order_id);
    builder
        .build()
        .map_err(|error| catalog_unexpected(format!("finalize Vortex Iceberg DataFile: {error}")))
}

/// Resolves the table's default Iceberg sort order into `DataFusion`
/// [`PhysicalSortExpr`]s and column names.
fn resolve_sort_order(
    table: &Table,
    target_schema: &Schema,
) -> (Vec<PhysicalSortExpr>, Vec<String>) {
    let sort_order = table.metadata().default_sort_order();
    let current_schema = table.metadata().current_schema();
    let mut exprs = Vec::with_capacity(sort_order.fields.len());
    let mut names = Vec::with_capacity(sort_order.fields.len());

    for field in &sort_order.fields {
        let Some(iceberg_field) = current_schema.field_by_id(field.source_id) else {
            continue;
        };
        let Ok(col_idx) = target_schema.index_of(&iceberg_field.name) else {
            continue;
        };
        let col_expr = Arc::new(datafusion::physical_expr::expressions::Column::new(
            &iceberg_field.name,
            col_idx,
        ));
        let descending = matches!(field.direction, SortDirection::Descending);
        let nulls_first = matches!(field.null_order, iceberg::spec::NullOrder::First);
        exprs.push(PhysicalSortExpr {
            expr: col_expr,
            options: SortOptions {
                descending,
                nulls_first,
            },
        });
        names.push(iceberg_field.name.clone());
    }
    (exprs, names)
}

/// Formats `partition` into Iceberg's partition subdirectory segment, or
/// `None` for unpartitioned tables.
fn format_partition_path(table: &Table, partition: &Struct) -> Option<String> {
    let spec = table.metadata().default_partition_spec();
    if spec.is_unpartitioned() || partition.fields().is_empty() {
        return None;
    }
    let parts: Vec<String> = spec
        .fields()
        .iter()
        .zip(partition.fields().iter())
        .map(|(field, value)| {
            let rendered = match value {
                Some(iceberg::spec::Literal::Primitive(prim)) => match prim {
                    iceberg::spec::PrimitiveLiteral::Boolean(v) => v.to_string(),
                    iceberg::spec::PrimitiveLiteral::Int(v) => v.to_string(),
                    iceberg::spec::PrimitiveLiteral::Long(v) => v.to_string(),
                    iceberg::spec::PrimitiveLiteral::String(v) => v.clone(),
                    other => format!("{other:?}"),
                },
                Some(other) => format!("{other:?}"),
                None => "null".to_owned(),
            };
            format!("{}={rendered}", field.name)
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Formats one Forge output object path matching [`super::identity::ForgeOutputIdentity`].
fn build_output_path(
    data_location: &str,
    partition_path: Option<&str>,
    attempt_id: Uuid,
    ordinal: u64,
    writer_uuid: Uuid,
) -> String {
    let root = data_location.trim_end_matches('/');
    let file_name = format!("{attempt_id}-{ordinal:05}-{writer_uuid}.vortex");
    match partition_path {
        Some(part) if !part.is_empty() => format!("{root}/{part}/{file_name}"),
        _ => format!("{root}/{file_name}"),
    }
}

/// Ranged [`VortexReadAt`] adapter over an Iceberg [`FileRead`] handle.
struct FileIoReadAt {
    reader: Arc<dyn FileRead>,
    size: u64,
    uri: Arc<str>,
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

/// Single-partition streaming `DataFusion` leaf plan that reads each input
/// `.vortex` file lazily, verifies its tenant seal, and reconciles columns to
/// `schema` by field ID.
#[derive(Debug)]
struct VortexInputsExec {
    schema: SchemaRef,
    file_io: iceberg::io::FileIO,
    inputs: Vec<(String, u64)>,
    tenant: DataTenantId,
    cancel: tokio_util::sync::CancellationToken,
    properties: Arc<PlanProperties>,
}

impl VortexInputsExec {
    fn new(
        schema: SchemaRef,
        file_io: iceberg::io::FileIO,
        inputs: Vec<(String, u64)>,
        tenant: DataTenantId,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Self {
        let properties = Arc::new(PlanProperties::new(
            EquivalenceProperties::new(Arc::clone(&schema)),
            Partitioning::UnknownPartitioning(1),
            EmissionType::Incremental,
            Boundedness::Bounded,
        ));
        Self {
            schema,
            file_io,
            inputs,
            tenant,
            cancel,
            properties,
        }
    }
}

impl DisplayAs for VortexInputsExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "VortexInputsExec: files={}", self.inputs.len())
    }
}

impl ExecutionPlan for VortexInputsExec {
    fn name(&self) -> &'static str {
        "VortexInputsExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        Vec::new()
    }

    fn apply_expressions(
        &self,
        _f: &mut dyn FnMut(&Arc<dyn PhysicalExpr>) -> datafusion::error::Result<TreeNodeRecursion>,
    ) -> datafusion::error::Result<TreeNodeRecursion> {
        Ok(TreeNodeRecursion::Continue)
    }

    fn with_new_children(
        self: Arc<Self>,
        _children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
        Ok(self)
    }

    fn execute(
        &self,
        _partition: usize,
        _context: Arc<TaskContext>,
    ) -> datafusion::error::Result<SendableRecordBatchStream> {
        let target_schema = Arc::clone(&self.schema);
        let file_io = self.file_io.clone();
        let inputs = self.inputs.clone();
        let tenant = self.tenant;
        let cancel = self.cancel.clone();

        let stream = futures_util::stream::iter(inputs)
            .map(move |(path, size)| {
                let target_schema = Arc::clone(&target_schema);
                let file_io = file_io.clone();
                let cancel = cancel.clone();
                async move {
                    if cancel.is_cancelled() {
                        return Err(datafusion::error::DataFusionError::Execution(
                            "Forge Vortex rewrite cancelled".to_owned(),
                        ));
                    }
                    stream_one_vortex_file(&file_io, &path, size, tenant, target_schema).await
                }
            })
            .buffered(1)
            .try_flatten();

        Ok(Box::pin(RecordBatchStreamAdapter::new(
            Arc::clone(&self.schema),
            stream,
        )))
    }
}

/// Opens one `.vortex` input via `file_io`, verifies its tenant seal, and
/// returns a stream of `RecordBatch`es aligned to `target_schema` by field ID.
async fn stream_one_vortex_file(
    file_io: &iceberg::io::FileIO,
    path: &str,
    size: u64,
    tenant: DataTenantId,
    target_schema: SchemaRef,
) -> datafusion::error::Result<
    futures_util::stream::BoxStream<'static, datafusion::error::Result<RecordBatch>>,
> {
    let input = file_io
        .new_input(path)
        .map_err(|error| datafusion::error::DataFusionError::External(Box::new(error)))?;
    let file_size = if size > 0 {
        size
    } else {
        input
            .metadata()
            .await
            .map_err(|error| datafusion::error::DataFusionError::External(Box::new(error)))?
            .size
    };
    let reader: Arc<dyn FileRead> = Arc::from(
        input
            .reader()
            .await
            .map_err(|error| datafusion::error::DataFusionError::External(Box::new(error)))?,
    );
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
        .map_err(|error| datafusion::error::DataFusionError::External(Box::new(error)))?;

    let sealed_schema = VortexSeal::read_schema(&vxf, tenant)
        .map_err(|error| datafusion::error::DataFusionError::External(Box::new(error)))?;

    if vxf.row_count() == 0 {
        return Ok(futures_util::stream::empty().boxed());
    }

    let layout_reader = vxf
        .layout_reader()
        .map_err(|error| datafusion::error::DataFusionError::External(Box::new(error)))?;

    let arrow_session = session.clone();
    let sealed_physical = storage_schema(&sealed_schema);
    let arrow_stream = ScanBuilder::new(session, layout_reader)
        .with_ordered(true)
        .into_array_stream()
        .map_err(|error| datafusion::error::DataFusionError::External(Box::new(error)))?
        .map(move |chunk| {
            let array = chunk
                .map_err(|error| datafusion::error::DataFusionError::External(Box::new(error)))?;
            let batch = vortex_array_to_batch(array, &sealed_physical, &arrow_session)?;
            align_batch_to_schema(&batch, &sealed_physical, &target_schema)
        })
        .boxed();

    Ok(arrow_stream)
}

/// Converts a decoded Vortex struct array into an Arrow [`RecordBatch`] matching
/// `sealed_schema`.
fn vortex_array_to_batch(
    array: vortex::array::ArrayRef,
    sealed_schema: &SchemaRef,
    session: &vortex::session::VortexSession,
) -> datafusion::error::Result<RecordBatch> {
    let struct_field =
        arrow::datatypes::Field::new_struct("", sealed_schema.fields().clone(), false);
    let mut ctx = session.create_execution_ctx();
    let arrow_array = array
        .execute_arrow(Some(&struct_field), &mut ctx)
        .map_err(|error| datafusion::error::DataFusionError::External(Box::new(error)))?;
    let struct_array = arrow_array.as_struct();
    RecordBatch::try_new(Arc::clone(sealed_schema), struct_array.columns().to_vec())
        .map_err(Into::into)
}

/// Aligns `batch` (with `source_schema`) to `target_schema` by Iceberg field ID,
/// filling any newly added columns with typed nulls.
fn align_batch_to_schema(
    batch: &RecordBatch,
    source_schema: &Schema,
    target_schema: &SchemaRef,
) -> datafusion::error::Result<RecordBatch> {
    let mut by_field_id: HashMap<&str, usize> =
        HashMap::with_capacity(source_schema.fields().len());
    for (idx, field) in source_schema.fields().iter().enumerate() {
        if let Some(id) = field.metadata().get(PARQUET_FIELD_ID) {
            by_field_id.insert(id.as_str(), idx);
        }
    }

    let mut columns: Vec<ArrayRef> = Vec::with_capacity(target_schema.fields().len());
    for target_field in target_schema.fields() {
        let source_idx = target_field
            .metadata()
            .get(PARQUET_FIELD_ID)
            .and_then(|id| by_field_id.get(id.as_str()).copied())
            .or_else(|| source_schema.index_of(target_field.name()).ok());
        match source_idx {
            Some(idx) => {
                let col = batch.column(idx);
                if col.data_type() == target_field.data_type() {
                    columns.push(Arc::clone(col));
                } else {
                    let cast = arrow::compute::cast(col, target_field.data_type())?;
                    columns.push(cast);
                }
            }
            None => {
                columns.push(new_null_array(target_field.data_type(), batch.num_rows()));
            }
        }
    }
    RecordBatch::try_new(Arc::clone(target_schema), columns).map_err(Into::into)
}

/// Wraps an unexpected Forge rewrite detail in [`ForgeError::Catalog`].
fn catalog_unexpected(detail: String) -> ForgeError {
    ForgeError::Catalog(iceberg::Error::new(iceberg::ErrorKind::Unexpected, detail))
}
