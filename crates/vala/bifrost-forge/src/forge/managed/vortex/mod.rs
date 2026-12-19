//! Thin Bifrost/Vortex adapter over [`iceberg_compaction_core::managed::rewrite`].
//!
//! `iceberg_compaction_core` owns the generic streaming Iceberg rewrite
//! pipeline (v3 row-lineage preservation, per-file position and equality delete
//! application, field-ID schema alignment, governed `DataFusion` sorting and
//! fast-path streaming, partition fan-out, rolling output lifecycle, clean
//! cancellation/upload drain, and attempt-ledger event emission).
//!
//! This module supplies only the Bifrost/Vortex-specific components:
//! - [`reader::VortexFormatReader`] with tenant-seal verification and
//!   `storage_schema` mapping
//! - [`writer::VortexFormatWriterFactory`] wrapping [`bifrost_storage::vortex::BifrostVortexWriter`]
//!   and [`super::variant_combine::CombinedVariantLayout`] shredding
//! - [`path::ForgeVortexPathGenerator`] enforcing [`super::identity::ForgeOutputIdentity`]

use std::sync::Arc;

use iceberg::spec::{DataFile, FormatVersion};
use iceberg::table::Table;
use iceberg_compaction_core::CompactionError;
use iceberg_compaction_core::compaction::CompactionPlan;
use iceberg_compaction_core::managed::ManagedExecutionContext;
#[cfg(test)]
use iceberg_compaction_core::managed::rewrite::RewriteExecutionMetrics;
use iceberg_compaction_core::managed::rewrite::{
    ManagedRewritePipeline, ManagedRewriteRequest, append_row_lineage_fields,
    resolve_sort_key_names,
};
use uuid::Uuid;
use wyrd_spec::DataTenantId;

use crate::forge::error::ForgeError;
use bifrost_storage::vortex::storage_schema;

use super::policy::ForgeTablePolicy;

mod path;
mod reader;
mod writer;

#[cfg(test)]
mod tests;

/// Returns whether every data file in `plan` is a Vortex object so
/// [`rewrite_vortex_plan`] owns the rewrite (including any attached position
/// and equality delete files).
pub(super) fn is_vortex_plan(plan: &CompactionPlan) -> bool {
    !plan.file_group.data_files.is_empty()
        && plan
            .file_group
            .data_files
            .iter()
            .all(|task| task.data_file_path.ends_with(".vortex"))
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
    /// Governed execution context owning cancellation, memory pool, spill disk
    /// manager, and the attempt-wide output ledger/observer.
    pub(super) context: &'a ManagedExecutionContext,
    /// Table time-axis column name.
    pub(super) time_column: &'a str,
    /// Table Bloom-indexed column names.
    pub(super) bloom_columns: &'a [String],
}

/// Executes one Vortex compaction plan through [`ManagedRewritePipeline`] using
/// tenant-verified Vortex reads, `CombinedVariantLayout` shredding,
/// [`bifrost_storage::vortex::BifrostVortexWriter`] encoding, and
/// [`super::identity::ForgeOutputIdentity`] path validation.
///
/// # Errors
///
/// Returns [`ForgeError::Shutdown`] when cancelled, [`ForgeError::Catalog`]
/// when reading, sorting, partitioning, sealing, or uploading fails,
/// [`ForgeError::InvalidConfig`] when the selected partition spec cannot be
/// resolved, or [`ForgeError::Invariant`] when a generated output path fails
/// [`super::identity::ForgeOutputIdentity::validate`].
pub(super) async fn rewrite_vortex_plan(
    params: VortexRewriteParams<'_>,
) -> Result<Vec<DataFile>, ForgeError> {
    rewrite_vortex_plan_inner(
        params,
        #[cfg(test)]
        None,
    )
    .await
}

/// Internal entry point for [`rewrite_vortex_plan`] accepting optional
/// test-owned per-rewrite execution metrics.
///
/// # Errors
///
/// Same as [`rewrite_vortex_plan`].
async fn rewrite_vortex_plan_inner(
    params: VortexRewriteParams<'_>,
    #[cfg(test)] test_metrics: Option<Arc<RewriteExecutionMetrics>>,
) -> Result<Vec<DataFile>, ForgeError> {
    let current_schema = params.table.metadata().current_schema();
    if params
        .table
        .metadata()
        .partition_spec_by_id(params.policy.partition_spec_id)
        .is_none()
    {
        return Err(ForgeError::InvalidConfig {
            detail: format!(
                "table metadata has no partition spec {}",
                params.policy.partition_spec_id
            ),
        });
    }

    let target_schema = Arc::new(
        iceberg::arrow::schema_to_arrow_schema(current_schema).map_err(ForgeError::Catalog)?,
    );
    let preserve_row_lineage = params.table.metadata().format_version() >= FormatVersion::V3;
    let internal_target_schema = if preserve_row_lineage {
        append_row_lineage_fields(&target_schema)
    } else {
        Arc::clone(&target_schema)
    };
    let physical_schema = storage_schema(&internal_target_schema);
    let variant_layout = writer::combine_source_variant_layout(
        params.table.file_io(),
        &params.plan.file_group.data_files,
        &physical_schema,
        params.context,
    )
    .await?;

    let sort_order_id = i64::from(params.policy.sort_order_id);
    let sort_keys = resolve_sort_key_names(params.table, sort_order_id);
    let row_block_size = writer::select_row_block_size(
        params.policy.row_group_target_bytes,
        params.policy.target_file_size_bytes,
    );
    let forge_root =
        bifrost_storage::catalog::layout::forge_data_root(params.table.metadata().location());

    let reader = Arc::new(reader::VortexFormatReader::new(
        params.table.file_io().clone(),
        params.tenant,
    ));
    let writer_factory = Arc::new(writer::VortexFormatWriterFactory::new(
        params.tenant,
        params.time_column.to_owned(),
        sort_keys,
        params.bloom_columns.to_vec(),
        row_block_size,
        variant_layout,
    ));
    let path_generator = Arc::new(path::ForgeVortexPathGenerator::new(
        params.policy.data_location.clone(),
        forge_root,
        params.attempt_id,
        params.policy.table_version,
        Uuid::new_v4(),
    ));

    #[cfg(test)]
    let metrics = test_metrics;
    #[cfg(not(test))]
    let metrics = None;

    ManagedRewritePipeline::execute(ManagedRewriteRequest {
        plan: params.plan,
        table: params.table,
        target_file_size_bytes: params.policy.target_file_size_bytes,
        partition_spec_id: params.policy.partition_spec_id,
        sort_order_id,
        context: params.context,
        reader,
        writer_factory,
        path_generator,
        metrics,
    })
    .await
    .map_err(map_compaction_error)
}

/// Maps generic [`CompactionError`] outcomes back to Forge's domain error
/// contract, preserving [`ForgeError::Shutdown`] and [`ForgeError::Invariant`].
fn map_compaction_error(error: CompactionError) -> ForgeError {
    match error {
        CompactionError::Cancelled { .. } => ForgeError::Shutdown,
        CompactionError::External(inner) => match inner.downcast::<ForgeError>() {
            Ok(forge_err) => *forge_err,
            Err(other) => ForgeError::Catalog(iceberg::Error::new(
                iceberg::ErrorKind::Unexpected,
                format!("Forge Vortex rewrite failed: {other}"),
            )),
        },
        CompactionError::Config(detail)
            if detail.starts_with("table metadata has no partition spec") =>
        {
            ForgeError::InvalidConfig { detail }
        }
        other => ForgeError::Catalog(iceberg::Error::new(
            iceberg::ErrorKind::Unexpected,
            format!("Forge Vortex rewrite failed: {other}"),
        )),
    }
}
