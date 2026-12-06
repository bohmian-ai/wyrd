//! Streaming Vortex sort-and-rewrite pipeline for Forge managed compaction.
//!
//! `iceberg-compaction-core` reads and writes Parquet exclusively. When a
//! planned compaction group consists of Vortex data files (including any
//! attached position and equality delete files), this module streams every
//! input object through `table.file_io()` with tenant-seal verification,
//! preserves Iceberg v3 row lineage (`_row_id` and
//! `_last_updated_sequence_number`), applies per-file position and equality
//! deletes, sorts by the selected Iceberg sort order through `DataFusion`'s
//! `SortExec` under the attempt's governed [`ManagedExecutionContext`] runtime
//! (sharing Forge's memory pool and charged `forge-spill` disk manager), fans
//! out by computed partition values under the selected output partition spec,
//! and streams rolling target-sized `.vortex` outputs through
//! [`BifrostVortexWriter`] using the exact
//! [`super::identity::ForgeOutputIdentity`] path grammar.
//!
//! Single-writer plans merge-sort globally across all scan partitions.
//! Multi-writer plans (bounded strictly by the plan's admitted
//! `recommended_executor_parallelism`) sort each writer shard independently so
//! every emitted `.vortex` file is sorted by the Iceberg sort order while
//! key ranges across sibling output files may overlap and output completion
//! order is unspecified.
//!
//! On cancellation or sibling failure, workers stop accepting new sealed
//! outputs, close their receiver channel to unblock encoding threads, and
//! drain already-started uploads to completion so no multipart upload is
//! abandoned on drop. Every opened object path is recorded in the attempt
//! ledger before storage I/O so retries safely reclaim partial outputs.

use std::collections::HashMap;
use std::fmt;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::variant_combine::{CombinedVariantLayout, variant_field_paths};
use arrow::array::{Array as _, ArrayRef, AsArray as _, Int64Array, RecordBatch, new_null_array};
use arrow::compute::SortOptions;
use arrow::datatypes::{DataType, Field, Int64Type, Schema, SchemaRef};
use datafusion::common::tree_node::TreeNodeRecursion;
use datafusion::execution::disk_manager::DiskManager;
use datafusion::execution::{SpillFile, SpillWriter, TaskContext};
use datafusion::physical_expr::{
    EquivalenceProperties, LexOrdering, PhysicalExpr, PhysicalSortExpr,
};
use datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec;
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::repartition::RepartitionExec;
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::physical_plan::sorts::sort_preserving_merge::SortPreservingMergeExec;
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    SendableRecordBatchStream,
};
use datafusion::prelude::{SessionConfig, SessionContext};
use futures_util::future::BoxFuture;
use futures_util::stream::FuturesUnordered;
use futures_util::{FutureExt as _, StreamExt as _, TryStreamExt as _};
use iceberg::arrow::RecordBatchPartitionSplitter;
use iceberg::io::FileRead;
use iceberg::metadata_columns::{
    RESERVED_COL_NAME_LAST_UPDATED_SEQUENCE_NUMBER, RESERVED_COL_NAME_ROW_ID,
    RESERVED_FIELD_ID_LAST_UPDATED_SEQUENCE_NUMBER, RESERVED_FIELD_ID_ROW_ID,
};
use iceberg::spec::{
    DataFile, DataFileBuilder, FormatVersion, PartitionSpec, PartitionSpecRef, SortDirection,
    Struct,
};
use iceberg::table::Table;
use iceberg::writer::file_writer::rolling_writer::{
    RollingCloseReason, RollingWriterEvent, RollingWriterObserver as _,
};
use iceberg_compaction_core::compaction::CompactionPlan;
use iceberg_compaction_core::managed::{
    AttemptId, ManagedExecutionContext, RewriteEvent, RollingObserverBridge,
};
use tokio_util::sync::CancellationToken;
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
    BifrostVortexWriter, SHARED_ONPAIR_TRAINING_BYTES, SharedOnPairParsers, VortexSeal,
    VortexWriterOptions, bifrost_session, storage_schema,
};

use super::identity::ForgeOutputIdentity;
use super::policy::ForgeTablePolicy;

/// Maximum number of partition writers kept open simultaneously during one
/// Vortex compaction rewrite across all parallel writer workers.
///
/// Bounding active writers caps open spill file descriptors and retained Vortex
/// encoder buffers regardless of output partition cardinality. When a new
/// partition arrives at capacity, the largest open writer (breaking ties by
/// least-recently-used order) is sealed and handed to the upload pipeline first.
const MAX_OPEN_PARTITION_WRITERS: usize = 16;

/// Sub-batch row slice ceiling for small-target tables (`< 1 MiB`) so rolling
/// triggers accurately on small fixtures without overshooting.
const SMALL_TARGET_SUB_BATCH_ROWS: usize = 1_024;

/// Sub-batch row slice ceiling for medium-target tables (`1 MiB..64 MiB`) so
/// one batch never overshoots a multi-megabyte target file size.
const MEDIUM_TARGET_SUB_BATCH_ROWS: usize = 4_096;

/// Sub-batch row slice ceiling for production-sized tables (`>= 64 MiB`),
/// matching `DataFusion`'s default 8,192-row batch size and Vortex's default
/// row block size to avoid redundant slicing overhead.
const LARGE_TARGET_SUB_BATCH_ROWS: usize = 8_192;

/// Maximum evenly-strided input files sampled across a compaction plan when
/// pre-training shared [`SharedOnPairParsers`] dictionaries.
const ONPAIR_STRATIFIED_MAX_FILES: usize = 64;

/// Maximum leading rows projected from each sampled input file during
/// stratified OnPair dictionary pre-training.
const ONPAIR_STRATIFIED_ROWS_PER_FILE: u64 = 256;

/// Floor on per-column bytes collected from each sampled input file (`4 KiB`)
/// so a 64-file sample yields up to `256 KiB` total per UTF-8 column.
const ONPAIR_STRATIFIED_MIN_BYTES_PER_FILE: usize = 4 * 1024;

/// Small-target threshold (`1 MiB`) below which compact row blocks and small
/// sub-batch slicing are used.
const SMALL_TARGET_THRESHOLD_BYTES: u64 = 1024 * 1024;

/// Medium-target threshold (`64 MiB`) below which 4,096-row sub-batches are
/// used to prevent single-batch target-size overshoot.
const MEDIUM_TARGET_THRESHOLD_BYTES: u64 = 64 * 1024 * 1024;

/// Test-only per-rewrite instrumentation tracking admitted scan/writer fanout
/// and simultaneous open partition writers without sharing global state across
/// concurrent tests.
#[cfg(test)]
#[derive(Default, Debug)]
struct VortexRewriteTestMetrics {
    /// Number of `DataFusion` scan partitions scheduled for this rewrite.
    scan_partitions: std::sync::atomic::AtomicUsize,
    /// Number of parallel Vortex writer workers scheduled for this rewrite.
    writer_workers: std::sync::atomic::AtomicUsize,
    /// Currently open partition writers across all workers in this rewrite.
    active_open_writers: std::sync::atomic::AtomicUsize,
    /// Peak simultaneously open partition writers observed during this rewrite.
    peak_open_writers: std::sync::atomic::AtomicUsize,
    /// Optional writer-local ordinal whose spill read stream injects an I/O
    /// error after yielding its first chunk (after destination writer creation).
    fail_spill_read_after_first_chunk_ordinal: Option<u64>,
}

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
    /// Optional table-scoped pre-trained [`SharedOnPairParsers`] shared across
    /// all `BinPack` plans for this table. When `None`, this rewrite runs a
    /// plan-local stratified pre-training sample.
    pub(super) shared_onpair_parsers: Option<Arc<SharedOnPairParsers>>,
}

/// Executes one Vortex compaction plan by streaming input files through
/// tenant-verified Vortex reads, preserving v3 row lineage, applying per-file
/// position and equality deletes, sorting under Forge's governed `DataFusion`
/// runtime, fanning out by computed partition values under the selected output
/// partition spec, and streaming rolling target-sized `.vortex` outputs.
///
/// Scan and writer fanout are strictly bounded by
/// `params.plan.recommended_executor_parallelism().clamp(1, MAX_OPEN_PARTITION_WRITERS)`
/// so execution never exceeds the parallelism reserved by Forge's admission
/// queue. When total input bytes fit within the 1.5× single-group soft ceiling
/// (`target_file_size_bytes * 3 / 2`, safely below Iceberg's 1.8× oversized
/// ceiling), execution uses one writer with a 1.5× rolling ceiling while
/// keeping full parallel scan and merge-sort upstream so a `BinPack` group that
/// expands slightly during re-encoding emits one clean file without a stub
/// remainder, while still rolling safely if a pathological input expands past
/// 1.5× target. Larger plans use multi-writer sharded sorting rolling at
/// `target_file_size_bytes` (so every output file is individually sorted by the
/// Iceberg sort order while sibling file key ranges may overlap and output
/// files complete in unspecified order).
///
/// # Cancellation, Partial Progress, and Retry
///
/// Cancellation is cooperative via `params.context.cancellation()`. When
/// cancelled or when any worker fails, workers stop accepting new sealed
/// outputs, close their channel to unblock blocking encoders, drain any
/// already-started uploads cleanly to completion (avoiding abandoned multipart
/// uploads), and drop all local spill files. Every object path is recorded in
/// the attempt ledger before storage I/O so unsettled partial outputs remain
/// reclaimable by orphan GC on retry.
///
/// # Errors
///
/// Returns [`ForgeError::Shutdown`] when cancelled, [`ForgeError::Catalog`]
/// when reading, sorting, partitioning, sealing, or uploading fails,
/// [`ForgeError::InvalidConfig`] when the selected partition spec cannot be
/// resolved, or [`ForgeError::Invariant`] when a generated output path fails
/// [`ForgeOutputIdentity::validate`].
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

/// Internal implementation of [`rewrite_vortex_plan`] accepting optional
/// test-owned per-rewrite metrics so concurrent tests never share global
/// counters.
///
/// # Errors
///
/// Returns [`ForgeError::Shutdown`] if cancelled, [`ForgeError::InvalidConfig`]
/// if the policy's partition spec is missing from table metadata,
/// [`ForgeError::Catalog`] if scanning, sorting, writing, or uploading fails or
/// if an input object's seal does not prove `params.tenant`, or
/// [`ForgeError::Invariant`] if a generated output path fails
/// [`ForgeOutputIdentity::validate`].
async fn rewrite_vortex_plan_inner(
    params: VortexRewriteParams<'_>,
    #[cfg(test)] test_metrics: Option<Arc<VortexRewriteTestMetrics>>,
) -> Result<Vec<DataFile>, ForgeError> {
    let ledger = params.context.ledger();
    let attempt_key = AttemptId::from_uuid(params.attempt_id);

    if params.context.is_cancelled() {
        ledger.emit(RewriteEvent::Cancelled {
            attempt_id: attempt_key,
            outputs: ledger.outputs(),
        });
        return Err(ForgeError::Shutdown);
    }

    let current_schema = Arc::clone(params.table.metadata().current_schema());
    let output_partition_spec: PartitionSpecRef = Arc::clone(
        params
            .table
            .metadata()
            .partition_spec_by_id(params.policy.partition_spec_id)
            .ok_or_else(|| ForgeError::InvalidConfig {
                detail: format!(
                    "table metadata has no partition spec {}",
                    params.policy.partition_spec_id
                ),
            })?,
    );
    let preserve_row_lineage = params.table.metadata().format_version() >= FormatVersion::V3;

    let target_schema = Arc::new(
        iceberg::arrow::schema_to_arrow_schema(&current_schema).map_err(ForgeError::Catalog)?,
    );
    let internal_target_schema = if preserve_row_lineage {
        append_row_lineage_fields(&target_schema)
    } else {
        Arc::clone(&target_schema)
    };
    let physical_schema = storage_schema(&internal_target_schema);

    let (sort_exprs, sort_key_names) =
        resolve_sort_order(params.table, params.policy.sort_order_id, &physical_schema);

    let plan_deletes =
        load_plan_deletes(params.table.file_io(), params.plan, &physical_schema).await?;
    let input_tasks: Vec<VortexInputTask> = params
        .plan
        .file_group
        .data_files
        .iter()
        .map(|task| {
            let data_seq = task.data_sequence_number.unwrap_or(task.sequence_number);
            let pos_deletes: std::collections::HashSet<i64> = plan_deletes
                .position_deletes
                .get(&task.data_file_path)
                .map(|entries| {
                    entries
                        .iter()
                        .filter(|(delete_seq, _)| *delete_seq >= data_seq)
                        .map(|(_, pos)| *pos)
                        .collect()
                })
                .unwrap_or_default();
            let mut seen_eq_paths = std::collections::HashSet::new();
            let eq_deletes: Vec<EqualityDeleteSet> = task
                .deletes
                .iter()
                .filter(|del| del.file_type == iceberg::spec::DataContentType::EqualityDeletes)
                .filter(|del| seen_eq_paths.insert(del.file_path.as_str()))
                .filter_map(|del| {
                    plan_deletes
                        .equality_deletes
                        .get(&del.file_path)
                        .filter(|eq| eq.sequence_number > data_seq)
                        .cloned()
                })
                .collect();
            VortexInputTask {
                path: task.data_file_path.clone(),
                size: task.length,
                first_row_id: task.first_row_id,
                data_sequence_number: task.data_sequence_number,
                pos_deletes: Arc::new(pos_deletes),
                eq_deletes,
            }
        })
        .collect();

    let runtime_env = params.context.runtime_env();
    let admitted_parallelism = params
        .plan
        .recommended_executor_parallelism()
        .clamp(1, MAX_OPEN_PARTITION_WRITERS);
    let scan_partitions = admitted_parallelism.min(input_tasks.len().max(1)).max(1);

    let plan_input_bytes: u64 = params
        .plan
        .file_group
        .data_files
        .iter()
        .map(|task| task.length)
        .sum();
    let single_group_soft_ceiling = params.policy.target_file_size_bytes.saturating_mul(3) / 2;
    let is_single_group = plan_input_bytes <= single_group_soft_ceiling;
    let (writer_parallelism, roll_target_bytes, roll_soft_limit) = if is_single_group {
        // Keep a single-group plan (<= 1.5× target input) on one writer with
        // full parallel scan + merge-sort upstream and a 1.5× soft rolling
        // trigger on the writer's encoded-size estimate (matching
        // `architecture/bifrost-design.md`) so modest re-encoding expansion
        // avoids unnecessary stub files while larger expansion still rolls.
        (1, single_group_soft_ceiling, single_group_soft_ceiling)
    } else {
        let expected_outputs =
            usize::try_from((plan_input_bytes / params.policy.target_file_size_bytes).max(1))
                .unwrap_or(MAX_OPEN_PARTITION_WRITERS);
        let max_writers = if is_single_current_partition(
            &params.plan.file_group.data_files,
            &output_partition_spec,
        ) {
            admitted_parallelism
        } else {
            (admitted_parallelism / 4).clamp(1, 4)
        };
        let writers = scan_partitions
            .min(expected_outputs)
            .min(max_writers)
            .max(1);
        let target = params.policy.target_file_size_bytes;
        (writers, target, target.saturating_mul(85) / 100)
    };
    let per_writer_open_cap = (MAX_OPEN_PARTITION_WRITERS / writer_parallelism).max(1);

    #[cfg(test)]
    if let Some(metrics) = &test_metrics {
        metrics
            .scan_partitions
            .store(scan_partitions, Ordering::Relaxed);
        metrics
            .writer_workers
            .store(writer_parallelism, Ordering::Relaxed);
    }

    let mut session_config = SessionConfig::new().with_target_partitions(scan_partitions);
    // Compress external sort spills with LZ4 frame so wide-table compactions
    // avoid saturating NVMe bandwidth with uncompressed Arrow IPC runs.
    session_config.options_mut().execution.spill_compression =
        datafusion::config::SpillCompression::Lz4Frame;
    let session_ctx = SessionContext::new_with_config_rt(session_config, Arc::clone(&runtime_env));

    let local_cancel = params.context.cancellation().child_token();
    let scan: Arc<dyn ExecutionPlan> = Arc::new(VortexInputsExec::new(
        Arc::clone(&physical_schema),
        params.table.file_io().clone(),
        input_tasks,
        scan_partitions,
        params.tenant,
        preserve_row_lineage,
        local_cancel.clone(),
    ));

    let root_plan: Arc<dyn ExecutionPlan> = if writer_parallelism == 1 {
        if let Some(ordering) = LexOrdering::new(sort_exprs) {
            let sorted: Arc<dyn ExecutionPlan> =
                Arc::new(SortExec::new(ordering.clone(), scan).with_preserve_partitioning(true));
            if scan_partitions > 1 {
                Arc::new(SortPreservingMergeExec::new(ordering, sorted))
            } else {
                sorted
            }
        } else if scan_partitions > 1 {
            Arc::new(CoalescePartitionsExec::new(scan))
        } else {
            scan
        }
    } else {
        let distributed: Arc<dyn ExecutionPlan> = if scan_partitions == writer_parallelism {
            scan
        } else {
            Arc::new(
                RepartitionExec::try_new(scan, Partitioning::RoundRobinBatch(writer_parallelism))
                    .map_err(|error| {
                    catalog_unexpected(format!("Forge Vortex repartition failed: {error}"))
                })?,
            )
        };
        if let Some(ordering) = LexOrdering::new(sort_exprs) {
            Arc::new(SortExec::new(ordering, distributed).with_preserve_partitioning(true))
        } else {
            distributed
        }
    };

    let task_ctx = session_ctx.task_ctx();
    let mut streams = Vec::with_capacity(writer_parallelism);
    for partition in 0..writer_parallelism {
        let stream = root_plan
            .execute(partition, Arc::clone(&task_ctx))
            .map_err(|error| {
                catalog_unexpected(format!("Forge Vortex sort execute failed: {error}"))
            })?;
        streams.push(stream);
    }

    let forge_root = crate::catalog::layout::forge_data_root(params.table.metadata().location());
    let writer_uuid = Uuid::new_v4();
    let next_local_ordinal = Arc::new(AtomicU64::new(0));
    let variant_layout = Arc::new(
        if variant_field_paths(physical_schema.fields()).is_empty() {
            CombinedVariantLayout::default()
        } else {
            let session = bifrost_session(laned_vortex_runtime());
            let mut opened = Vec::with_capacity(params.plan.file_group.data_files.len());
            for task in &params.plan.file_group.data_files {
                let input = params
                    .table
                    .file_io()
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
                        catalog_unexpected(format!(
                            "open source Vortex footer for Variant layout combine: {error}"
                        ))
                    })?;
                opened.push(vxf);
            }
            CombinedVariantLayout::combine_vortex_sources(
                &physical_schema,
                &opened,
                &session,
                &crate::parquet::BIFROST_VARIANT_SHREDDING,
            )
            .await
            .map_err(|error| {
                catalog_unexpected(format!(
                    "combine Forge Vortex source Variant layouts: {error}"
                ))
            })?
        },
    );

    let writer_row_block_size = (params.policy.row_group_target_bytes
        < SMALL_TARGET_THRESHOLD_BYTES
        || params.policy.target_file_size_bytes < SMALL_TARGET_THRESHOLD_BYTES)
        .then_some(SMALL_TARGET_SUB_BATCH_ROWS);
    let upload_concurrency = if writer_parallelism == 1 { 4 } else { 2 };

    let shared_onpair_parsers = match params.shared_onpair_parsers.clone() {
        Some(shared) => shared,
        None => {
            pretrain_shared_onpair_parsers(
                params.table.file_io(),
                &params.plan.file_group.data_files,
                &physical_schema,
                params.tenant,
                admitted_parallelism.clamp(1, 8),
                &local_cancel,
            )
            .await
        }
    };

    let bridge = ledger.writer_bridge();
    let mut worker_futs = Vec::with_capacity(streams.len());
    for stream in streams {
        let partition_splitter = if output_partition_spec.is_unpartitioned() {
            None
        } else {
            Some(
                RecordBatchPartitionSplitter::try_new_with_computed_values(
                    Arc::clone(&current_schema),
                    Arc::clone(&output_partition_spec),
                )
                .map_err(ForgeError::Catalog)?,
            )
        };
        let worker_cfg = VortexWriterWorkerConfig {
            disk_manager: Arc::clone(&runtime_env.disk_manager),
            iceberg_schema: Arc::clone(&current_schema),
            partition_spec: Arc::clone(&output_partition_spec),
            partition_splitter,
            data_location: params.policy.data_location.clone(),
            forge_root: forge_root.clone(),
            table_version: params.policy.table_version,
            attempt_id: params.attempt_id,
            writer_uuid,
            next_local_ordinal: Arc::clone(&next_local_ordinal),
            roll_target_bytes,
            roll_soft_limit,
            is_single_group,
            row_block_size: writer_row_block_size,
            per_writer_open_cap,
            upload_concurrency,
            time_column: params.time_column.to_owned(),
            sort_keys: sort_key_names.clone(),
            bloom_columns: params.bloom_columns.to_vec(),
            tenant: params.tenant,
            cancel: local_cancel.clone(),
            variant_layout: Arc::clone(&variant_layout),
            shared_onpair_parsers: Arc::clone(&shared_onpair_parsers),
            #[cfg(test)]
            test_metrics: test_metrics.clone(),
        };
        worker_futs.push(run_vortex_writer_worker(
            stream,
            worker_cfg,
            &params,
            &bridge,
            &forge_root,
            &target_schema,
        ));
    }

    let worker_results = futures_util::future::join_all(worker_futs).await;

    if params.context.is_cancelled() {
        ledger.emit(RewriteEvent::Cancelled {
            attempt_id: attempt_key,
            outputs: ledger.outputs(),
        });
        return Err(ForgeError::Shutdown);
    }

    let mut output_files = Vec::new();
    let mut plan_output_bytes: u64 = 0;
    for res in worker_results {
        match res {
            Ok((files, bytes)) => {
                plan_output_bytes = plan_output_bytes.saturating_add(bytes);
                output_files.extend(files);
            }
            Err(error) => {
                ledger.emit(RewriteEvent::Failed {
                    attempt_id: attempt_key,
                    message: error.to_string(),
                    outputs: ledger.outputs(),
                });
                return Err(error);
            }
        }
    }

    let cumulative_bytes = ledger.add_output_bytes(plan_output_bytes);
    ledger.emit(RewriteEvent::Succeeded {
        attempt_id: attempt_key,
        output_bytes: cumulative_bytes,
        outputs: ledger.outputs(),
    });

    Ok(output_files)
}

/// Configuration owned by one parallel Vortex writer+upload worker pipeline.
struct VortexWriterWorkerConfig {
    /// Governed spill disk manager for temporary `.vortex` outputs.
    disk_manager: Arc<DiskManager>,
    /// Current Iceberg schema used to format partition directory segments.
    iceberg_schema: iceberg::spec::SchemaRef,
    /// Target Iceberg partition specification.
    partition_spec: PartitionSpecRef,
    /// Per-worker computed-value partition splitter (`None` when unpartitioned).
    partition_splitter: Option<RecordBatchPartitionSplitter>,
    /// Base Forge data location for this table version.
    data_location: String,
    /// Table Forge data root used to validate every output path.
    forge_root: String,
    /// Target table version embedded in validated output identities.
    table_version: wyrd_spec::vala::ids::TableVersion,
    /// Attempt identity embedded in every output path.
    attempt_id: Uuid,
    /// Plan-scoped writer UUID paired with `next_local_ordinal`.
    writer_uuid: Uuid,
    /// Plan-wide monotonic ordinal allocator shared by all writer workers.
    next_local_ordinal: Arc<AtomicU64>,
    /// Effective rolling target file size in bytes (`1.5×` target for single-group
    /// plans, `target_file_size_bytes` for multi-output plans).
    roll_target_bytes: u64,
    /// Soft byte limit at which an open partition writer rolls to a new file.
    roll_soft_limit: u64,
    /// Whether total plan input fits within the `1.5×` single-group soft ceiling.
    is_single_group: bool,
    /// Optional Vortex row-block size override for small-target fixtures.
    row_block_size: Option<usize>,
    /// Maximum open partition writers permitted inside this worker.
    per_writer_open_cap: usize,
    /// Maximum concurrent streaming uploads driven by this worker.
    upload_concurrency: usize,
    /// Table time-axis column name.
    time_column: String,
    /// Table sort-key column names.
    sort_keys: Vec<String>,
    /// Table Bloom-indexed column names.
    bloom_columns: Vec<String>,
    /// Authenticated tenant bound to every output seal.
    tenant: DataTenantId,
    /// Plan-wide cooperative cancellation token.
    cancel: CancellationToken,
    /// Combined Variant shredding layout derived from all source Vortex footers.
    variant_layout: Arc<CombinedVariantLayout>,
    /// Stratified pre-trained OnPair parsers shared across every UTF-8 column
    /// chunk and output file emitted by this compaction job.
    shared_onpair_parsers: Arc<SharedOnPairParsers>,
    /// Optional test-owned per-rewrite metrics for active/peak open writers.
    #[cfg(test)]
    test_metrics: Option<Arc<VortexRewriteTestMetrics>>,
}

/// Drives one partition stream through a dedicated blocking [`BifrostVortexWriter`]
/// thread and bounded concurrent streaming uploads.
///
/// # Cancellation and Partial Progress
///
/// Cancellation or any sibling upload/encoding error cancels the worker's
/// shared token, stops accepting new sealed outputs, closes `sealed_rx` to
/// unblock the blocking encoder thread, and drains every already-started
/// upload future to completion so no multipart upload is dropped mid-flight.
/// All temporary spill files are released before this function returns.
///
/// # Errors
///
/// Returns [`ForgeError::Shutdown`] when cancelled, [`ForgeError::Catalog`]
/// when streaming, encoding, sealing, or uploading fails, or
/// [`ForgeError::Invariant`] when an output path fails identity validation.
async fn run_vortex_writer_worker(
    mut stream: SendableRecordBatchStream,
    cfg: VortexWriterWorkerConfig,
    params: &VortexRewriteParams<'_>,
    bridge: &RollingObserverBridge,
    forge_root: &str,
    target_schema: &Schema,
) -> Result<(Vec<DataFile>, u64), ForgeError> {
    let upload_concurrency = cfg.upload_concurrency.max(1);
    let (batch_tx, mut batch_rx) = tokio::sync::mpsc::channel::<RecordBatch>(4);
    let (sealed_tx, mut sealed_rx) =
        tokio::sync::mpsc::channel::<Result<SealedVortexTemp, ForgeError>>(upload_concurrency);

    let local_cancel = cfg.cancel.clone();
    #[cfg(test)]
    let upload_test_metrics = cfg.test_metrics.clone();
    let writer_task = tokio::task::spawn_blocking(move || {
        let mut touch_seq: u64 = 0;
        let mut open_writers: HashMap<Struct, OpenVortexOutput> = HashMap::new();

        #[cfg(test)]
        let decrement_open = |metrics: &Option<Arc<VortexRewriteTestMetrics>>, count: usize| {
            if count > 0
                && let Some(metrics) = metrics
            {
                metrics
                    .active_open_writers
                    .fetch_sub(count, Ordering::Relaxed);
            }
        };

        let seal_one = |open: OpenVortexOutput,
                        close_reason: RollingCloseReason|
         -> Result<SealedVortexTemp, ForgeError> {
            let OpenVortexOutput {
                output_path,
                local_ordinal,
                partition,
                spill_file,
                writer,
                ..
            } = open;
            let (summary, _seal, mut sink) = writer.finish(cfg.tenant, None).map_err(|error| {
                catalog_unexpected(format!("finish BifrostVortexWriter: {error}"))
            })?;
            sink.flush()
                .map_err(|error| catalog_unexpected(format!("flush Vortex temp file: {error}")))?;
            sink.inner.finish().map_err(|error| {
                catalog_unexpected(format!("finalize Vortex temp spill file: {error}"))
            })?;
            drop(sink);
            Ok(SealedVortexTemp {
                output_path,
                local_ordinal,
                partition,
                close_reason,
                spill_file,
                footer: summary.footer().clone(),
            })
        };

        let sub_rows = if cfg.roll_target_bytes < SMALL_TARGET_THRESHOLD_BYTES {
            SMALL_TARGET_SUB_BATCH_ROWS
        } else if cfg.roll_target_bytes < MEDIUM_TARGET_THRESHOLD_BYTES {
            MEDIUM_TARGET_SUB_BATCH_ROWS
        } else {
            LARGE_TARGET_SUB_BATCH_ROWS
        };
        let soft_limit = cfg.roll_soft_limit;

        while let Some(batch) = batch_rx.blocking_recv() {
            if cfg.cancel.is_cancelled() {
                #[cfg(test)]
                decrement_open(&cfg.test_metrics, open_writers.len());
                return;
            }

            let mut offset = 0_usize;
            while offset < batch.num_rows() {
                if cfg.cancel.is_cancelled() {
                    #[cfg(test)]
                    decrement_open(&cfg.test_metrics, open_writers.len());
                    return;
                }
                let len = (batch.num_rows() - offset).min(sub_rows);
                let raw_slice = if offset == 0 && len == batch.num_rows() {
                    batch.clone()
                } else {
                    batch.slice(offset, len)
                };
                offset += len;

                let partitioned_slices: Vec<(Struct, RecordBatch)> = match &cfg.partition_splitter {
                    Some(splitter) => match splitter.split(&raw_slice) {
                        Ok(parts) => parts
                            .into_iter()
                            .map(|(key, part_batch)| (key.data().clone(), part_batch))
                            .collect(),
                        Err(error) => {
                            #[cfg(test)]
                            decrement_open(&cfg.test_metrics, open_writers.len());
                            let _ = sealed_tx.blocking_send(Err(ForgeError::Catalog(error)));
                            return;
                        }
                    },
                    None => vec![(Struct::empty(), raw_slice)],
                };

                for (partition_struct, part_slice) in partitioned_slices {
                    if cfg.cancel.is_cancelled() {
                        #[cfg(test)]
                        decrement_open(&cfg.test_metrics, open_writers.len());
                        return;
                    }
                    if part_slice.num_rows() == 0 {
                        continue;
                    }
                    let slice = if cfg.variant_layout.is_unshredded() {
                        part_slice
                    } else {
                        match cfg.variant_layout.shred(&part_slice) {
                            Ok(shredded) => shredded,
                            Err(error) => {
                                #[cfg(test)]
                                decrement_open(&cfg.test_metrics, open_writers.len());
                                let _ = sealed_tx.blocking_send(Err(catalog_unexpected(format!(
                                    "shred Forge Vortex variant batch: {error}"
                                ))));
                                return;
                            }
                        }
                    };
                    let slice_schema = slice.schema();
                    let slice_bytes = slice.get_array_memory_size() as u64;

                    // Roll before adding `slice` when the open writer has reached
                    // `soft_limit`. Single-group plans (`plan_input_bytes <= 1.5× target`)
                    // apply the 1.5× soft trigger against both `written_bytes()` and
                    // Vortex's `writer_estimated_size()` so bytes still buffered in
                    // Vortex count toward rolling (matching
                    // `architecture/bifrost-design.md`), without the multi-group 85%
                    // pre-write projection.
                    let should_roll = open_writers.get(&partition_struct).is_some_and(|existing| {
                        let written = existing.written_bytes();
                        let compressed_est = existing.writer_estimated_size();
                        if cfg.is_single_group {
                            return written >= soft_limit || compressed_est >= soft_limit;
                        }
                        let existing_uncompressed = existing.estimated_bytes();
                        let projected = if compressed_est > 0 && existing_uncompressed > 0 {
                            let added_compressed = u64::try_from(
                                u128::from(slice_bytes).saturating_mul(u128::from(compressed_est))
                                    / u128::from(existing_uncompressed),
                            )
                            .unwrap_or(slice_bytes)
                            .min(slice_bytes);
                            compressed_est.saturating_add(added_compressed)
                        } else {
                            existing_uncompressed.saturating_add(slice_bytes)
                        };
                        written >= soft_limit
                            || compressed_est >= soft_limit
                            || (existing_uncompressed > 0 && projected > soft_limit)
                    });
                    if should_roll {
                        let finished = open_writers
                            .remove(&partition_struct)
                            .expect("invariant: checked writer exists for partition");
                        #[cfg(test)]
                        decrement_open(&cfg.test_metrics, 1);
                        let sealed = seal_one(finished, RollingCloseReason::Threshold);
                        let is_err = sealed.is_err();
                        if sealed_tx.blocking_send(sealed).is_err() || is_err {
                            #[cfg(test)]
                            decrement_open(&cfg.test_metrics, open_writers.len());
                            return;
                        }
                    }

                    if !open_writers.contains_key(&partition_struct) {
                        if open_writers.len() >= cfg.per_writer_open_cap {
                            let evict_key = select_partition_to_evict(&open_writers)
                                .expect("invariant: open_writers is non-empty at capacity");
                            let evicted = open_writers
                                .remove(&evict_key)
                                .expect("invariant: selected eviction key exists");
                            #[cfg(test)]
                            decrement_open(&cfg.test_metrics, 1);
                            let sealed = seal_one(evicted, RollingCloseReason::Threshold);
                            let is_err = sealed.is_err();
                            if sealed_tx.blocking_send(sealed).is_err() || is_err {
                                #[cfg(test)]
                                decrement_open(&cfg.test_metrics, open_writers.len());
                                return;
                            }
                        }
                        let local_ordinal = cfg.next_local_ordinal.fetch_add(1, Ordering::Relaxed);
                        let partition_path = format_partition_path(
                            &cfg.partition_spec,
                            &cfg.iceberg_schema,
                            &partition_struct,
                        );
                        let output_path = build_output_path(
                            &cfg.data_location,
                            partition_path.as_deref(),
                            cfg.attempt_id,
                            local_ordinal,
                            cfg.writer_uuid,
                        );
                        if let Err(error) = ForgeOutputIdentity::validate(
                            &output_path,
                            &cfg.forge_root,
                            cfg.attempt_id,
                            cfg.table_version,
                        ) {
                            #[cfg(test)]
                            decrement_open(&cfg.test_metrics, open_writers.len());
                            let _ = sealed_tx.blocking_send(Err(error));
                            return;
                        }
                        let opened = match OpenVortexOutput::try_new(
                            &cfg.disk_manager,
                            &slice_schema,
                            output_path,
                            local_ordinal,
                            partition_struct.clone(),
                            VortexWriterOptions {
                                time_column: Some(&cfg.time_column),
                                sort_keys: &cfg.sort_keys,
                                bloom_columns: &cfg.bloom_columns,
                                row_block_size: cfg.row_block_size,
                                compression_preset: None,
                                shared_onpair_parsers: Some(Arc::clone(&cfg.shared_onpair_parsers)),
                            },
                        ) {
                            Ok(opened) => opened,
                            Err(error) => {
                                #[cfg(test)]
                                decrement_open(&cfg.test_metrics, open_writers.len());
                                let _ = sealed_tx.blocking_send(Err(error));
                                return;
                            }
                        };
                        open_writers.insert(partition_struct.clone(), opened);
                        #[cfg(test)]
                        if let Some(metrics) = &cfg.test_metrics {
                            let live =
                                metrics.active_open_writers.fetch_add(1, Ordering::Relaxed) + 1;
                            metrics.peak_open_writers.fetch_max(live, Ordering::Relaxed);
                        }
                    }

                    let writer_state = open_writers
                        .get_mut(&partition_struct)
                        .expect("invariant: writer opened above for partition");
                    if let Err(error) = writer_state.write_batch(&slice) {
                        #[cfg(test)]
                        decrement_open(&cfg.test_metrics, open_writers.len());
                        let _ = sealed_tx.blocking_send(Err(error));
                        return;
                    }
                    writer_state.touch(touch_seq);
                    touch_seq = touch_seq.saturating_add(1);
                }
            }
        }

        let mut remaining: Vec<OpenVortexOutput> = open_writers.into_values().collect();
        while let Some(finished) = remaining.pop() {
            if cfg.cancel.is_cancelled() {
                #[cfg(test)]
                decrement_open(&cfg.test_metrics, remaining.len() + 1);
                return;
            }
            #[cfg(test)]
            decrement_open(&cfg.test_metrics, 1);
            let sealed = seal_one(finished, RollingCloseReason::Final);
            let is_err = sealed.is_err();
            if sealed_tx.blocking_send(sealed).is_err() || is_err {
                #[cfg(test)]
                decrement_open(&cfg.test_metrics, remaining.len());
                return;
            }
        }
    });

    let pump_cancel = local_cancel.clone();
    let pump_fut = async move {
        let mut result: Result<(), ForgeError> = Ok(());
        loop {
            let next_item = tokio::select! {
                biased;
                () = pump_cancel.cancelled() => break,
                item = stream.next() => item,
            };
            let Some(batch_result) = next_item else {
                break;
            };
            let batch = match batch_result {
                Ok(batch) => batch,
                Err(error) => {
                    result = Err(catalog_unexpected(format!(
                        "Forge Vortex sort stream failed: {error}"
                    )));
                    pump_cancel.cancel();
                    break;
                }
            };
            if batch.num_rows() == 0 {
                continue;
            }
            let send_outcome = tokio::select! {
                biased;
                () = pump_cancel.cancelled() => break,
                res = batch_tx.send(batch) => res,
            };
            if send_outcome.is_err() {
                break;
            }
        }
        drop(batch_tx);
        result
    };

    let upload_cancel = local_cancel.clone();
    let upload_fut = async move {
        let mut output_files = Vec::new();
        let mut total_output_bytes: u64 = 0;
        let mut result: Result<(), ForgeError> = Ok(());
        let mut in_flight = FuturesUnordered::new();
        let mut rx_closed = false;

        loop {
            if rx_closed && in_flight.is_empty() {
                break;
            }
            let can_recv = !rx_closed && in_flight.len() < upload_concurrency;
            if can_recv && !in_flight.is_empty() {
                tokio::select! {
                    biased;
                    () = upload_cancel.cancelled() => break,
                    Some(upload_res) = in_flight.next() => {
                        match upload_res {
                            Ok((data_file, uploaded_bytes)) => {
                                total_output_bytes = total_output_bytes.saturating_add(uploaded_bytes);
                                output_files.push(data_file);
                            }
                            Err(error) => {
                                result = Err(error);
                                upload_cancel.cancel();
                                break;
                            }
                        }
                    }
                    maybe_sealed = sealed_rx.recv() => {
                        match maybe_sealed {
                            Some(Ok(sealed)) => {
                                in_flight.push(upload_sealed_vortex(
                                    sealed,
                                    params,
                                    bridge,
                                    forge_root,
                                    target_schema,
                                    &upload_cancel,
                                    #[cfg(test)]
                                    upload_test_metrics.as_deref(),
                                ));
                            }
                            Some(Err(error)) => {
                                result = Err(error);
                                upload_cancel.cancel();
                                break;
                            }
                            None => {
                                rx_closed = true;
                            }
                        }
                    }
                }
            } else if can_recv {
                let next_sealed = tokio::select! {
                    biased;
                    () = upload_cancel.cancelled() => break,
                    item = sealed_rx.recv() => item,
                };
                match next_sealed {
                    Some(Ok(sealed)) => {
                        in_flight.push(upload_sealed_vortex(
                            sealed,
                            params,
                            bridge,
                            forge_root,
                            target_schema,
                            &upload_cancel,
                            #[cfg(test)]
                            upload_test_metrics.as_deref(),
                        ));
                    }
                    Some(Err(error)) => {
                        result = Err(error);
                        upload_cancel.cancel();
                        break;
                    }
                    None => {
                        rx_closed = true;
                    }
                }
            } else {
                let next_done = tokio::select! {
                    biased;
                    () = upload_cancel.cancelled() => break,
                    item = in_flight.next() => item,
                };
                let Some(upload_res) = next_done else {
                    continue;
                };
                match upload_res {
                    Ok((data_file, uploaded_bytes)) => {
                        total_output_bytes = total_output_bytes.saturating_add(uploaded_bytes);
                        output_files.push(data_file);
                    }
                    Err(error) => {
                        result = Err(error);
                        upload_cancel.cancel();
                        break;
                    }
                }
            }
        }
        // Close `sealed_rx` first to stop accepting new sealed files and
        // immediately unblock `writer_task` if it is waiting in
        // `blocking_send`, then drain every already-started upload future to
        // completion so no open multipart upload is abandoned on drop.
        drop(sealed_rx);
        while let Some(upload_res) = in_flight.next().await {
            if let Err(error) = upload_res
                && result.is_ok()
                && !matches!(error, ForgeError::Shutdown)
            {
                result = Err(error);
            }
        }
        result.map(|()| (output_files, total_output_bytes))
    };

    let (pump_res, upload_res) = tokio::join!(pump_fut, upload_fut);

    let join_res = writer_task
        .await
        .map_err(|error| catalog_unexpected(format!("Forge Vortex writer task panicked: {error}")));

    let (output_files, plan_output_bytes) = upload_res?;
    pump_res?;
    join_res?;

    Ok((output_files, plan_output_bytes))
}

/// Returns whether every input file in `data_files` is guaranteed to emit into
/// at most one output partition under `current_spec`.
fn is_single_current_partition(
    data_files: &[iceberg::scan::FileScanTask],
    current_spec: &PartitionSpec,
) -> bool {
    if current_spec.is_unpartitioned() {
        return true;
    }
    let Some(first_file) = data_files.first() else {
        return true;
    };
    let first_partition = first_file.partition.as_ref();
    data_files.iter().all(|file| {
        let uses_current_spec = file
            .partition_spec
            .as_deref()
            .is_some_and(|spec| spec.spec_id() == current_spec.spec_id());
        uses_current_spec && file.partition.as_ref() == first_partition
    })
}

/// Adapter letting [`BifrostVortexWriter`] write directly into a governed
/// `DataFusion` [`SpillWriter`] charged to the process scratch ledger while
/// tracking actual compressed bytes written.
struct SpillWriteSink {
    /// Underlying governed spill writer.
    inner: Box<dyn SpillWriter>,
    /// Cumulative compressed bytes written to `inner`.
    written_bytes: Arc<std::sync::atomic::AtomicU64>,
}

impl Write for SpillWriteSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.written_bytes
            .fetch_add(written as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// One sealed `.vortex` spill file ready to be streamed to object storage and
/// turned into a [`DataFile`].
///
/// Owns `spill_file` so dropping it on any error or cancellation deletes the
/// temporary file and returns its scratch bytes to the ledger.
struct SealedVortexTemp {
    /// Canonical destination object path under the Forge table version root.
    output_path: String,
    /// Writer-local ordinal mapped onto the attempt-wide ledger by [`RollingObserverBridge`].
    local_ordinal: u64,
    /// Partition tuple computed under the selected output partition spec.
    partition: Struct,
    /// Why this rolling output closed (`Threshold` or `Final`).
    close_reason: RollingCloseReason,
    /// Governed RAII spill file holding the sealed Vortex bytes.
    spill_file: Arc<dyn SpillFile>,
    /// Vortex footer carrying exact column statistics for Iceberg manifest metrics.
    footer: vortex::file::Footer,
}

/// One open rolling `.vortex` output backed by a governed [`SpillFile`].
struct OpenVortexOutput {
    /// Canonical destination object path under the Forge table version root.
    output_path: String,
    /// Writer-local ordinal mapped onto the attempt-wide ledger by [`RollingObserverBridge`].
    local_ordinal: u64,
    /// Partition tuple computed under the selected output partition spec.
    partition: Struct,
    /// Governed RAII spill file; dropping deletes the file and releases scratch bytes.
    spill_file: Arc<dyn SpillFile>,
    /// Streaming Vortex encoder writing into `spill_file` through [`SpillWriteSink`].
    writer: BifrostVortexWriter<SpillWriteSink>,
    /// Uncompressed Arrow byte estimate used before the first Vortex block flush.
    estimated_bytes: u64,
    /// Shared counter of actual compressed bytes flushed to [`SpillWriteSink`].
    written_bytes: Arc<std::sync::atomic::AtomicU64>,
    /// Monotonic sequence number of the last batch written to this partition,
    /// used as an LRU tie-breaker when evicting at [`MAX_OPEN_PARTITION_WRITERS`].
    last_used_seq: u64,
}

impl OpenVortexOutput {
    /// Opens a new rolling `.vortex` output backed by a charged temp file from
    /// `disk_manager`.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Catalog`] when the spill file cannot be created or
    /// opened, or when [`BifrostVortexWriter`] refuses `physical_schema` or
    /// `options`.
    fn try_new(
        disk_manager: &Arc<DiskManager>,
        physical_schema: &SchemaRef,
        output_path: String,
        local_ordinal: u64,
        partition: Struct,
        options: VortexWriterOptions<'_>,
    ) -> Result<Self, ForgeError> {
        let spill_file = disk_manager
            .create_tmp_file("forge-vortex-output")
            .map_err(|error| {
                catalog_unexpected(format!("create Forge Vortex temp file: {error}"))
            })?;
        let written_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let writer_sink = SpillWriteSink {
            inner: spill_file.open_writer().map_err(|error| {
                catalog_unexpected(format!("open Forge Vortex temp writer: {error}"))
            })?,
            written_bytes: Arc::clone(&written_bytes),
        };
        let writer = BifrostVortexWriter::try_new_with_options(
            writer_sink,
            physical_schema,
            &output_path,
            options,
        )
        .map_err(|error| catalog_unexpected(format!("open BifrostVortexWriter: {error}")))?;
        Ok(Self {
            output_path,
            local_ordinal,
            partition,
            spill_file,
            writer,
            estimated_bytes: 0,
            written_bytes,
            last_used_seq: 0,
        })
    }

    /// Encodes `batch` into the underlying Vortex writer and updates the byte
    /// estimate used for rolling decisions.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::Catalog`] when encoding or writing to the charged
    /// spill file fails (including scratch budget exhaustion).
    fn write_batch(&mut self, batch: &RecordBatch) -> Result<(), ForgeError> {
        self.estimated_bytes = self
            .estimated_bytes
            .saturating_add(batch.get_array_memory_size() as u64);
        self.writer
            .write(batch)
            .map_err(|error| catalog_unexpected(format!("write Vortex batch: {error}")))
    }

    /// Returns the cumulative uncompressed Arrow byte estimate written so far.
    fn estimated_bytes(&self) -> u64 {
        self.estimated_bytes
    }

    /// Returns Vortex's compressed file-size estimate (excluding footer).
    fn writer_estimated_size(&self) -> u64 {
        self.writer.estimated_size()
    }

    /// Returns the actual compressed bytes written to the spill sink so far.
    fn written_bytes(&self) -> u64 {
        self.written_bytes
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Records the monotonic sequence number of the latest write to this writer.
    fn touch(&mut self, seq: u64) {
        self.last_used_seq = seq;
    }

    /// Returns the monotonic sequence number of the latest write to this writer.
    fn last_used_seq(&self) -> u64 {
        self.last_used_seq
    }
}

/// Selects the open partition writer to close and flush when `open_writers`
/// reaches [`MAX_OPEN_PARTITION_WRITERS`].
///
/// Prefers the writer with the largest `estimated_bytes` (to seal the fullest
/// file first and reduce small-file fragmentation) and breaks ties by the
/// smallest `last_used_seq` (least recently used).
fn select_partition_to_evict(open_writers: &HashMap<Struct, OpenVortexOutput>) -> Option<Struct> {
    open_writers
        .iter()
        .max_by(|(_, left), (_, right)| {
            left.estimated_bytes()
                .cmp(&right.estimated_bytes())
                .then_with(|| right.last_used_seq().cmp(&left.last_used_seq()))
        })
        .map(|(partition, _)| partition.clone())
}

/// Validates `sealed`'s output identity, streams its governed spill file to
/// `table.file_io()` without materializing the full object in memory, reports
/// open and close events through `bridge`, and constructs the Iceberg
/// [`DataFile`].
///
/// # Cancellation and Multipart Lifecycle
///
/// Cancellation is checked before opening the spill stream or destination
/// writer so queued uploads exit immediately with [`ForgeError::Shutdown`]
/// without starting storage I/O. The local spill stream is opened before
/// creating the destination writer so a local spill-open failure never opens a
/// remote multipart upload. Once `output.writer().await` succeeds, any spill
/// read or chunk write error is retained while `writer.close().await` is still
/// attempted for lifecycle cleanup before returning the original error; the
/// failed output is withheld from the handoff while its `OutputOpened` ledger
/// entry remains recorded for reclamation.
///
/// # Errors
///
/// Returns [`ForgeError::Invariant`] if `output_path` fails
/// [`ForgeOutputIdentity::validate`], [`ForgeError::Shutdown`] if cancelled
/// before opening or after closing, or [`ForgeError::Catalog`] if reading the
/// spill stream, uploading, or constructing the [`DataFile`] fails.
async fn upload_sealed_vortex(
    sealed: SealedVortexTemp,
    params: &VortexRewriteParams<'_>,
    bridge: &RollingObserverBridge,
    forge_root: &str,
    target_schema: &Schema,
    cancel: &CancellationToken,
    #[cfg(test)] test_metrics: Option<&VortexRewriteTestMetrics>,
) -> Result<(DataFile, u64), ForgeError> {
    let SealedVortexTemp {
        output_path,
        local_ordinal,
        partition,
        close_reason,
        spill_file,
        footer,
    } = sealed;

    ForgeOutputIdentity::validate(
        &output_path,
        forge_root,
        params.attempt_id,
        params.policy.table_version,
    )?;

    if cancel.is_cancelled() || params.context.is_cancelled() {
        return Err(ForgeError::Shutdown);
    }

    // Open the local spill stream before creating the destination writer so a
    // local read-open failure never opens a remote multipart upload.
    let chunk_stream = spill_file
        .read_stream()
        .map_err(|error| catalog_unexpected(format!("open Forge Vortex spill stream: {error}")))?;

    #[cfg(test)]
    let mut chunk_stream: std::pin::Pin<
        Box<dyn futures_util::Stream<Item = datafusion::error::Result<bytes::Bytes>> + Send>,
    > = if test_metrics.and_then(|m| m.fail_spill_read_after_first_chunk_ordinal)
        == Some(local_ordinal)
    {
        Box::pin(futures_util::stream::unfold(
            (chunk_stream, false, false),
            |(mut inner, yielded_first, failed)| async move {
                if failed {
                    return None;
                }
                let next = inner.next().await?;
                if yielded_first {
                    return Some((
                        Err(datafusion::error::DataFusionError::Execution(
                            "injected Forge Vortex spill read failure".to_owned(),
                        )),
                        (inner, true, true),
                    ));
                }
                Some((next, (inner, true, false)))
            },
        ))
    } else {
        chunk_stream
    };
    #[cfg(not(test))]
    let mut chunk_stream = chunk_stream;

    // Record OutputOpened before touching object storage so an interrupted upload is reclaimable.
    bridge.on_event(RollingWriterEvent::OutputOpened {
        logical_ordinal: local_ordinal,
        path: output_path.clone(),
    });

    let output = params
        .table
        .file_io()
        .new_output(&output_path)
        .map_err(ForgeError::Catalog)?;
    let mut writer = output.writer().await.map_err(ForgeError::Catalog)?;

    let mut uploaded_bytes: u64 = 0;
    let mut transfer_error: Option<ForgeError> = None;
    while let Some(chunk_res) = chunk_stream.next().await {
        let chunk = match chunk_res {
            Ok(chunk) => chunk,
            Err(error) => {
                transfer_error = Some(catalog_unexpected(format!(
                    "read Forge Vortex spill stream: {error}"
                )));
                break;
            }
        };
        uploaded_bytes = uploaded_bytes.saturating_add(chunk.len() as u64);
        if let Err(error) = writer.write(chunk).await {
            transfer_error = Some(ForgeError::Catalog(error));
            break;
        }
    }

    let close_res = writer.close().await.map_err(ForgeError::Catalog);
    drop(chunk_stream);
    drop(spill_file);

    if let Some(error) = transfer_error {
        if let Err(close_error) = close_res {
            tracing::warn!(
                attempt_id = %params.attempt_id,
                output_path = %output_path,
                %close_error,
                "best-effort destination writer close failed after Forge Vortex upload transfer error"
            );
        }
        return Err(error);
    }
    close_res?;

    bridge.on_event(RollingWriterEvent::CloseSettled {
        logical_ordinal: local_ordinal,
        completion_ordinal: 0,
        path: output_path.clone(),
        reason: close_reason,
        output_files: Some(1),
    });

    if cancel.is_cancelled() || params.context.is_cancelled() {
        return Err(ForgeError::Shutdown);
    }

    let base_df = iceberg_data_file(target_schema, &footer, &output_path, uploaded_bytes)
        .map_err(|error| catalog_unexpected(format!("build Vortex Iceberg DataFile: {error}")))?;
    crate::parquet::variant_residual::VariantWriter::Forge
        .record(crate::vortex::evidence::variant_residual_share(&footer));

    let mut builder = DataFileBuilder::default();
    builder
        .content(base_df.content_type())
        .file_path(base_df.file_path().to_owned())
        .file_format(base_df.file_format())
        .partition(partition)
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
    let data_file = builder.build().map_err(|error| {
        catalog_unexpected(format!("finalize Vortex Iceberg DataFile: {error}"))
    })?;
    Ok((data_file, uploaded_bytes))
}

/// Appends Iceberg v3 row-lineage metadata fields (`_row_id` and
/// `_last_updated_sequence_number`) with their reserved Iceberg field IDs to
/// `schema` for internal rewrite scanning, sorting, and Vortex output writing.
fn append_row_lineage_fields(schema: &Schema) -> SchemaRef {
    let mut fields: Vec<Arc<Field>> = schema.fields().iter().cloned().collect();
    fields.push(Arc::new(
        Field::new(RESERVED_COL_NAME_ROW_ID, DataType::Int64, true).with_metadata(HashMap::from([
            (
                PARQUET_FIELD_ID.to_owned(),
                RESERVED_FIELD_ID_ROW_ID.to_string(),
            ),
        ])),
    ));
    fields.push(Arc::new(
        Field::new(
            RESERVED_COL_NAME_LAST_UPDATED_SEQUENCE_NUMBER,
            DataType::Int64,
            true,
        )
        .with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            RESERVED_FIELD_ID_LAST_UPDATED_SEQUENCE_NUMBER.to_string(),
        )])),
    ));
    Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone()))
}

/// Resolves the selected Iceberg sort order into `DataFusion`
/// [`PhysicalSortExpr`]s and column names.
fn resolve_sort_order(
    table: &Table,
    sort_order_id: i32,
    target_schema: &Schema,
) -> (Vec<PhysicalSortExpr>, Vec<String>) {
    let sort_order = table
        .metadata()
        .sort_order_by_id(i64::from(sort_order_id))
        .unwrap_or_else(|| table.metadata().default_sort_order());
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

/// Formats `partition` into Iceberg's URL-escaped partition subdirectory
/// segment using [`PartitionSpec::partition_to_path`], or `None` for
/// unpartitioned tables.
fn format_partition_path(
    spec: &PartitionSpec,
    schema: &iceberg::spec::SchemaRef,
    partition: &Struct,
) -> Option<String> {
    if spec.is_unpartitioned() || partition.fields().is_empty() {
        return None;
    }
    let rendered = spec.partition_to_path(partition, Arc::clone(schema));
    (!rendered.is_empty()).then_some(rendered)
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

/// Pre-loaded Iceberg position and equality delete sets for one compaction plan.
struct PlanDeletes {
    /// Target data file path -> list of `(delete_sequence_number, row_position)`.
    position_deletes: HashMap<String, Vec<(i64, i64)>>,
    /// Equality delete file path -> materialized equality delete set keyed
    /// against columns of `physical_schema`. Each data task attaches only the
    /// entries referenced by its own `deletes` list.
    equality_deletes: HashMap<String, EqualityDeleteSet>,
}

/// One Iceberg equality-delete file materialized as `arrow::row` encoded keys
/// for fast row-level filtering during Vortex compaction.
#[derive(Clone, Debug)]
struct EqualityDeleteSet {
    /// Iceberg sequence number of this equality-delete file; applies only to
    /// data files with strictly smaller sequence numbers.
    sequence_number: i64,
    /// Column indices into the rewrite's `physical_schema`.
    key_indices: Vec<usize>,
    /// `arrow::row` sort fields matching `key_indices` for key encoding.
    key_fields: Vec<arrow::row::SortField>,
    /// Encoded key bytes of every deleted row in this equality-delete file.
    deleted_rows: Arc<std::collections::HashSet<Vec<u8>>>,
}

/// Loads all Iceberg position-delete and equality-delete Parquet files attached
/// to `plan` via `file_io`.
///
/// # Errors
///
/// Returns [`ForgeError::Catalog`] if any delete file cannot be read or decoded.
async fn load_plan_deletes(
    file_io: &iceberg::io::FileIO,
    plan: &CompactionPlan,
    physical_schema: &Schema,
) -> Result<PlanDeletes, ForgeError> {
    let mut position_deletes: HashMap<String, Vec<(i64, i64)>> = HashMap::new();
    for del_task in &plan.file_group.position_delete_files {
        let delete_seq = del_task
            .data_sequence_number
            .unwrap_or(del_task.sequence_number);
        let bytes = file_io
            .new_input(&del_task.data_file_path)
            .map_err(ForgeError::Catalog)?
            .read()
            .await
            .map_err(ForgeError::Catalog)?;
        let batches: Vec<RecordBatch> =
            parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes)
                .map_err(|e| catalog_unexpected(format!("open position delete Parquet: {e}")))?
                .build()
                .map_err(|e| catalog_unexpected(format!("build position delete reader: {e}")))?
                .collect::<Result<_, _>>()
                .map_err(|e| catalog_unexpected(format!("read position delete batch: {e}")))?;
        for batch in batches {
            let paths = batch
                .column_by_name("file_path")
                .or_else(|| batch.columns().first())
                .and_then(|c| c.as_any().downcast_ref::<arrow::array::StringArray>())
                .ok_or_else(|| {
                    catalog_unexpected(
                        "position delete batch missing Utf8 file_path column".to_owned(),
                    )
                })?;
            let positions = batch
                .column_by_name("pos")
                .or_else(|| batch.columns().get(1))
                .and_then(|c| c.as_any().downcast_ref::<arrow::array::Int64Array>())
                .ok_or_else(|| {
                    catalog_unexpected("position delete batch missing Int64 pos column".to_owned())
                })?;
            for row in 0..batch.num_rows() {
                if !arrow::array::Array::is_null(paths, row)
                    && !arrow::array::Array::is_null(positions, row)
                {
                    position_deletes
                        .entry(paths.value(row).to_owned())
                        .or_default()
                        .push((delete_seq, positions.value(row)));
                }
            }
        }
    }

    let mut id_to_idx: HashMap<i32, usize> = HashMap::new();
    for (idx, field) in physical_schema.fields().iter().enumerate() {
        if let Some(id) = field
            .metadata()
            .get(PARQUET_FIELD_ID)
            .and_then(|s| s.parse::<i32>().ok())
        {
            id_to_idx.insert(id, idx);
        }
    }

    let mut equality_deletes = HashMap::with_capacity(plan.file_group.equality_delete_files.len());
    for del_task in &plan.file_group.equality_delete_files {
        if equality_deletes.contains_key(&del_task.data_file_path) {
            continue;
        }
        let delete_seq = del_task
            .data_sequence_number
            .unwrap_or(del_task.sequence_number);
        let bytes = file_io
            .new_input(&del_task.data_file_path)
            .map_err(ForgeError::Catalog)?
            .read()
            .await
            .map_err(ForgeError::Catalog)?;
        let reader = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(bytes)
            .map_err(|e| catalog_unexpected(format!("open equality delete Parquet: {e}")))?
            .build()
            .map_err(|e| catalog_unexpected(format!("build equality delete reader: {e}")))?;
        let del_schema = arrow::array::RecordBatchReader::schema(&reader);
        let mut key_indices = Vec::with_capacity(del_schema.fields().len());
        let mut key_types = Vec::with_capacity(del_schema.fields().len());
        let mut key_fields = Vec::with_capacity(del_schema.fields().len());
        for del_field in del_schema.fields() {
            let target_idx = del_field
                .metadata()
                .get(PARQUET_FIELD_ID)
                .and_then(|s| s.parse::<i32>().ok())
                .and_then(|id| id_to_idx.get(&id).copied())
                .or_else(|| physical_schema.index_of(del_field.name()).ok())
                .ok_or_else(|| {
                    catalog_unexpected(format!(
                        "equality delete column '{}' not found in table schema",
                        del_field.name()
                    ))
                })?;
            let target_type = physical_schema.field(target_idx).data_type().clone();
            key_indices.push(target_idx);
            key_fields.push(arrow::row::SortField::new(target_type.clone()));
            key_types.push(target_type);
        }
        let converter = arrow::row::RowConverter::new(key_fields.clone())
            .map_err(|e| catalog_unexpected(format!("build equality delete RowConverter: {e}")))?;
        let mut deleted_rows = std::collections::HashSet::new();
        for batch_res in reader {
            let batch = batch_res
                .map_err(|e| catalog_unexpected(format!("read equality delete batch: {e}")))?;
            let cols: Vec<arrow::array::ArrayRef> = batch
                .columns()
                .iter()
                .zip(&key_types)
                .map(|(col, target_type)| {
                    if col.data_type() == target_type {
                        Ok(Arc::clone(col))
                    } else {
                        arrow::compute::cast(col, target_type)
                    }
                })
                .collect::<Result<_, _>>()
                .map_err(|e| catalog_unexpected(format!("cast equality delete column: {e}")))?;
            let encoded = converter
                .convert_columns(&cols)
                .map_err(|e| catalog_unexpected(format!("encode equality delete keys: {e}")))?;
            for row in &encoded {
                deleted_rows.insert(row.as_ref().to_vec());
            }
        }
        if !deleted_rows.is_empty() {
            equality_deletes.insert(
                del_task.data_file_path.clone(),
                EqualityDeleteSet {
                    sequence_number: delete_seq,
                    key_indices,
                    key_fields,
                    deleted_rows: Arc::new(deleted_rows),
                },
            );
        }
    }

    Ok(PlanDeletes {
        position_deletes,
        equality_deletes,
    })
}

/// Applies applicable Iceberg position and equality deletes to one aligned
/// `RecordBatch` starting at physical row ordinal `batch_start`.
///
/// # Errors
///
/// Returns a `DataFusion` error if key encoding or Arrow batch filtering fails.
fn apply_deletes(
    batch: &RecordBatch,
    batch_start: i64,
    pos_deletes: &std::collections::HashSet<i64>,
    eq_deletes: &[EqualityDeleteSet],
) -> datafusion::error::Result<RecordBatch> {
    if (pos_deletes.is_empty() && eq_deletes.is_empty()) || batch.num_rows() == 0 {
        return Ok(batch.clone());
    }
    let mut keep = vec![true; batch.num_rows()];
    let mut any_deleted = false;
    if !pos_deletes.is_empty() {
        for (idx, flag) in keep.iter_mut().enumerate() {
            let pos = batch_start.saturating_add(i64::try_from(idx).unwrap_or(i64::MAX));
            if pos_deletes.contains(&pos) {
                *flag = false;
                any_deleted = true;
            }
        }
    }
    for eq in eq_deletes {
        let converter = arrow::row::RowConverter::new(eq.key_fields.clone())
            .map_err(|e| datafusion::error::DataFusionError::ArrowError(Box::new(e), None))?;
        let cols: Vec<arrow::array::ArrayRef> = eq
            .key_indices
            .iter()
            .map(|&col_idx| Arc::clone(batch.column(col_idx)))
            .collect();
        let encoded = converter
            .convert_columns(&cols)
            .map_err(|e| datafusion::error::DataFusionError::ArrowError(Box::new(e), None))?;
        for (idx, row) in encoded.iter().enumerate() {
            if keep[idx] && eq.deleted_rows.contains(row.as_ref()) {
                keep[idx] = false;
                any_deleted = true;
            }
        }
    }
    if !any_deleted {
        return Ok(batch.clone());
    }
    let mask = arrow::array::BooleanArray::from(keep);
    arrow::compute::filter_record_batch(batch, &mask)
        .map_err(|e| datafusion::error::DataFusionError::ArrowError(Box::new(e), None))
}

/// One input `.vortex` file scheduled for streaming read by [`VortexInputsExec`].
#[derive(Clone, Debug)]
struct VortexInputTask {
    /// Object path of the input `.vortex` file.
    path: String,
    /// Declared byte length of the input file, or `0` to stat on open.
    size: u64,
    /// Manifest `first_row_id` for v3 inherited `_row_id` synthesis.
    first_row_id: Option<i64>,
    /// Manifest `data_sequence_number` for v3 inherited `_last_updated_sequence_number`.
    data_sequence_number: Option<i64>,
    /// Physical row positions deleted from this input file by Iceberg position deletes.
    pos_deletes: Arc<std::collections::HashSet<i64>>,
    /// Iceberg equality-delete sets applicable to this input file.
    eq_deletes: Vec<EqualityDeleteSet>,
}

/// Ranged [`VortexReadAt`] adapter over an Iceberg [`FileRead`] handle.
struct FileIoReadAt {
    /// Underlying Iceberg ranged reader.
    reader: Arc<dyn FileRead>,
    /// Total object size in bytes.
    size: u64,
    /// Object URI for Vortex diagnostics.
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

/// Multi-partition streaming `DataFusion` leaf plan that shards input `.vortex`
/// files by size across `partitions`, reads each file lazily, verifies its
/// tenant seal, reconciles columns to `schema` strictly by field ID, and
/// synthesizes Iceberg v3 row lineage when enabled.
#[derive(Debug)]
struct VortexInputsExec {
    /// Internal physical Arrow schema emitted to `SortExec` and the Vortex writer.
    schema: SchemaRef,
    /// Table [`iceberg::io::FileIO`] used to open each input object.
    file_io: iceberg::io::FileIO,
    /// Size-balanced shards of input Vortex file tasks, one per output partition.
    partitions: Vec<Vec<VortexInputTask>>,
    /// Total input file count across all partitions for plan display.
    total_files: usize,
    /// Authenticated tenant every input seal must prove.
    tenant: DataTenantId,
    /// Whether Iceberg v3 row-lineage synthesis is active.
    preserve_row_lineage: bool,
    /// Cooperative cancellation token checked between input files.
    cancel: CancellationToken,
    /// Cached `DataFusion` plan properties.
    properties: Arc<PlanProperties>,
}

impl VortexInputsExec {
    /// Constructs a new [`VortexInputsExec`] sharding `inputs` across
    /// `num_partitions` size-balanced partitions.
    fn new(
        schema: SchemaRef,
        file_io: iceberg::io::FileIO,
        inputs: Vec<VortexInputTask>,
        num_partitions: usize,
        tenant: DataTenantId,
        preserve_row_lineage: bool,
        cancel: CancellationToken,
    ) -> Self {
        let total_files = inputs.len();
        let partitions = shard_input_tasks(inputs, num_partitions);
        let properties = Arc::new(PlanProperties::new(
            EquivalenceProperties::new(Arc::clone(&schema)),
            Partitioning::UnknownPartitioning(partitions.len()),
            EmissionType::Incremental,
            Boundedness::Bounded,
        ));
        Self {
            schema,
            file_io,
            partitions,
            total_files,
            tenant,
            preserve_row_lineage,
            cancel,
            properties,
        }
    }
}

/// Shards `inputs` across `num_partitions` buckets using size-balanced greedy
/// bin packing (largest files first into the lightest bucket) so parallel scan
/// and sort partitions finish evenly without stragglers.
fn shard_input_tasks(
    inputs: Vec<VortexInputTask>,
    num_partitions: usize,
) -> Vec<Vec<VortexInputTask>> {
    let bucket_count = num_partitions.clamp(1, inputs.len().max(1));
    if bucket_count == 1 {
        return vec![inputs];
    }
    let mut indexed: Vec<(usize, VortexInputTask)> = inputs.into_iter().enumerate().collect();
    indexed.sort_by(|(idx_a, a), (idx_b, b)| b.size.cmp(&a.size).then_with(|| idx_a.cmp(idx_b)));

    let mut buckets: Vec<Vec<VortexInputTask>> = (0..bucket_count).map(|_| Vec::new()).collect();
    let mut bucket_bytes: Vec<u64> = vec![0; bucket_count];
    for (_, task) in indexed {
        let target = (0..bucket_count)
            .min_by_key(|&idx| (bucket_bytes[idx], buckets[idx].len()))
            .unwrap_or(0);
        bucket_bytes[target] = bucket_bytes[target].saturating_add(task.size);
        buckets[target].push(task);
    }
    buckets
}

impl DisplayAs for VortexInputsExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "VortexInputsExec: files={}, partitions={}",
            self.total_files,
            self.partitions.len()
        )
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
        partition: usize,
        _context: Arc<TaskContext>,
    ) -> datafusion::error::Result<SendableRecordBatchStream> {
        let Some(inputs) = self.partitions.get(partition).cloned() else {
            return Err(datafusion::error::DataFusionError::Execution(format!(
                "VortexInputsExec partition {partition} out of bounds (partitions={})",
                self.partitions.len()
            )));
        };
        let target_schema = Arc::clone(&self.schema);
        let file_io = self.file_io.clone();
        let tenant = self.tenant;
        let preserve_row_lineage = self.preserve_row_lineage;
        let cancel = self.cancel.clone();

        let stream = futures_util::stream::iter(inputs)
            .map(move |task| {
                let target_schema = Arc::clone(&target_schema);
                let file_io = file_io.clone();
                let cancel = cancel.clone();
                async move {
                    if cancel.is_cancelled() {
                        return Err(datafusion::error::DataFusionError::Execution(
                            "Forge Vortex rewrite cancelled".to_owned(),
                        ));
                    }
                    stream_one_vortex_file(
                        &file_io,
                        task,
                        tenant,
                        preserve_row_lineage,
                        target_schema,
                    )
                    .await
                }
            })
            .buffered(2)
            .try_flatten();

        Ok(Box::pin(RecordBatchStreamAdapter::new(
            Arc::clone(&self.schema),
            stream,
        )))
    }
}

/// Opens one `.vortex` input via `file_io`, verifies its tenant seal, and
/// returns an ordered stream of `RecordBatch`es aligned to `target_schema`
/// strictly by field ID, synthesizing Iceberg v3 row lineage when enabled.
///
/// # Errors
///
/// Returns a `DataFusion` error when the object cannot be opened, its tenant
/// seal fails verification, or decoding/alignment fails.
async fn stream_one_vortex_file(
    file_io: &iceberg::io::FileIO,
    task: VortexInputTask,
    tenant: DataTenantId,
    preserve_row_lineage: bool,
    target_schema: SchemaRef,
) -> datafusion::error::Result<
    futures_util::stream::BoxStream<'static, datafusion::error::Result<RecordBatch>>,
> {
    let input = file_io
        .new_input(&task.path)
        .map_err(|error| datafusion::error::DataFusionError::External(Box::new(error)))?;
    let file_size = if task.size > 0 {
        task.size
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
        uri: Arc::from(task.path.as_str()),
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
    let alignment_plan =
        SchemaAlignmentPlan::new(&sealed_physical, &target_schema, preserve_row_lineage);
    let first_row_id = task.first_row_id;
    let data_sequence_number = task.data_sequence_number;
    let pos_deletes = task.pos_deletes;
    let eq_deletes = task.eq_deletes;
    let need_ordered_rows = preserve_row_lineage || !pos_deletes.is_empty();
    let mut next_row_offset: i64 = 0;

    let arrow_stream = ScanBuilder::new(session, layout_reader)
        .with_ordered(need_ordered_rows)
        .into_array_stream()
        .map_err(|error| datafusion::error::DataFusionError::External(Box::new(error)))?
        .map(move |chunk| {
            let array = chunk
                .map_err(|error| datafusion::error::DataFusionError::External(Box::new(error)))?;
            let batch = vortex_array_to_batch(array, &sealed_physical, &arrow_session)?;
            let batch_start = next_row_offset;
            let row_count = i64::try_from(batch.num_rows()).map_err(|_| {
                datafusion::error::DataFusionError::Execution(
                    "Vortex batch row count exceeds i64".to_owned(),
                )
            })?;
            next_row_offset = next_row_offset.checked_add(row_count).ok_or_else(|| {
                datafusion::error::DataFusionError::Execution(
                    "Vortex file row offset overflowed i64".to_owned(),
                )
            })?;
            let lineage = preserve_row_lineage.then_some(RowLineageContext {
                first_row_id,
                data_sequence_number,
                batch_start_row: batch_start,
            });
            let aligned = alignment_plan.apply(&batch, lineage)?;
            apply_deletes(&aligned, batch_start, &pos_deletes, &eq_deletes)
        })
        .boxed();

    Ok(arrow_stream)
}

/// Per-batch Iceberg v3 row-lineage inheritance parameters derived from the
/// input [`VortexInputTask`] and ordered scan position.
#[derive(Clone, Copy)]
struct RowLineageContext {
    /// Manifest `first_row_id` for the source file.
    first_row_id: Option<i64>,
    /// Manifest `data_sequence_number` for the source file.
    data_sequence_number: Option<i64>,
    /// Zero-based row ordinal of the first row in this batch within its source file.
    batch_start_row: i64,
}

/// Converts a decoded Vortex struct array into an Arrow [`RecordBatch`] matching
/// `sealed_schema`.
///
/// # Errors
///
/// Returns a `DataFusion` error when Arrow conversion or `RecordBatch`
/// construction fails.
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

/// One top-level UTF-8 column in the compaction target schema eligible for
/// stratified [`SharedOnPairParsers`] pre-training.
struct Utf8SampleTarget {
    /// Target column name used as the key in [`SharedOnPairParsers`].
    target_name: String,
    /// Optional Iceberg `PARQUET:field_id` used to match renamed source fields.
    field_id: Option<String>,
}

/// Returns up to `max_files` evenly-strided indices spanning `0..total`
/// (inclusive of the first and last file when `total > max_files >= 2`).
fn stratified_file_indices(total: usize, max_files: usize) -> Vec<usize> {
    if total == 0 || max_files == 0 {
        return Vec::new();
    }
    if total <= max_files {
        return (0..total).collect();
    }
    if max_files == 1 {
        return vec![0];
    }
    (0..max_files)
        .map(|i| i * (total - 1) / (max_files - 1))
        .collect()
}

/// Appends non-empty string values from `column` into `out` while strictly
/// enforcing `total_bytes <= byte_cap` before allocating each copy so
/// oversized strings can never bypass the budget.
fn collect_utf8_samples(
    column: &arrow::array::ArrayRef,
    data_type: &DataType,
    out: &mut Vec<String>,
    total_bytes: &mut usize,
    byte_cap: usize,
) {
    use arrow::array::{Array as _, GenericStringArray, StringViewArray};

    if *total_bytes >= byte_cap {
        return;
    }
    match data_type {
        DataType::Utf8 => {
            if let Some(arr) = column.as_any().downcast_ref::<GenericStringArray<i32>>() {
                for row in 0..arr.len() {
                    if !arr.is_null(row) {
                        let val = arr.value(row);
                        let remaining = byte_cap.saturating_sub(*total_bytes);
                        if val.is_empty() || val.len() > remaining {
                            continue;
                        }
                        *total_bytes = total_bytes.saturating_add(val.len());
                        out.push(val.to_owned());
                        if *total_bytes >= byte_cap {
                            break;
                        }
                    }
                }
            }
        }
        DataType::LargeUtf8 => {
            if let Some(arr) = column.as_any().downcast_ref::<GenericStringArray<i64>>() {
                for row in 0..arr.len() {
                    if !arr.is_null(row) {
                        let val = arr.value(row);
                        let remaining = byte_cap.saturating_sub(*total_bytes);
                        if val.is_empty() || val.len() > remaining {
                            continue;
                        }
                        *total_bytes = total_bytes.saturating_add(val.len());
                        out.push(val.to_owned());
                        if *total_bytes >= byte_cap {
                            break;
                        }
                    }
                }
            }
        }
        DataType::Utf8View => {
            if let Some(arr) = column.as_any().downcast_ref::<StringViewArray>() {
                for row in 0..arr.len() {
                    if !arr.is_null(row) {
                        let val = arr.value(row);
                        let remaining = byte_cap.saturating_sub(*total_bytes);
                        if val.is_empty() || val.len() > remaining {
                            continue;
                        }
                        *total_bytes = total_bytes.saturating_add(val.len());
                        out.push(val.to_owned());
                        if *total_bytes >= byte_cap {
                            break;
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// Coordinates and byte cap for one file's stratified OnPair sample window.
#[derive(Clone, Copy)]
struct SampleWindow {
    /// Zero-based index of this file within the stratified sample set.
    sample_pos: usize,
    /// Total number of files in the stratified sample set.
    sample_count: usize,
    /// Hard per-column byte budget for this file.
    per_file_byte_cap: usize,
}

/// Projects a deterministic strided window of up to
/// [`ONPAIR_STRATIFIED_ROWS_PER_FILE`] rows of the target UTF-8 columns from
/// one input Vortex file, returning per-target-column non-empty string samples
/// strictly capped at `window.per_file_byte_cap` bytes per column.
///
/// Errors are logged at `debug` level and skipped so best-effort pre-training
/// never interferes with the main scan's strict seal and error handling.
async fn sample_one_vortex_file(
    file_io: &iceberg::io::FileIO,
    task: &iceberg::scan::FileScanTask,
    targets: &[Utf8SampleTarget],
    tenant: DataTenantId,
    window: SampleWindow,
    cancel: &CancellationToken,
) -> Vec<(String, Vec<String>)> {
    if cancel.is_cancelled() {
        return Vec::new();
    }
    let Ok(input) = file_io.new_input(&task.data_file_path) else {
        return Vec::new();
    };
    let file_size = if task.length > 0 {
        task.length
    } else {
        match cancel.run_until_cancelled(input.metadata()).await {
            Some(Ok(meta)) => meta.size,
            Some(Err(error)) => {
                tracing::debug!(
                    path = %task.data_file_path,
                    %error,
                    "skipping OnPair stratified sample after metadata failure"
                );
                return Vec::new();
            }
            None => return Vec::new(),
        }
    };
    let reader: Arc<dyn FileRead> = match cancel.run_until_cancelled(input.reader()).await {
        Some(Ok(reader)) => Arc::from(reader),
        Some(Err(error)) => {
            tracing::debug!(
                path = %task.data_file_path,
                %error,
                "skipping OnPair stratified sample after reader open failure"
            );
            return Vec::new();
        }
        None => return Vec::new(),
    };
    let read_at: Arc<dyn VortexReadAt> = Arc::new(FileIoReadAt {
        reader,
        size: file_size,
        uri: Arc::from(task.data_file_path.as_str()),
    });

    let session = bifrost_session(laned_vortex_runtime());
    let vxf = match cancel
        .run_until_cancelled(
            session
                .open_options()
                .with_file_size(file_size)
                .include_metadata()
                .open_read(read_at),
        )
        .await
    {
        Some(Ok(vxf)) => vxf,
        Some(Err(error)) => {
            tracing::debug!(
                path = %task.data_file_path,
                %error,
                "skipping OnPair stratified sample after Vortex open failure"
            );
            return Vec::new();
        }
        None => return Vec::new(),
    };

    let Ok(sealed_schema) = VortexSeal::read_schema(&vxf, tenant) else {
        return Vec::new();
    };
    let row_count = vxf.row_count();
    let window_len = row_count.min(ONPAIR_STRATIFIED_ROWS_PER_FILE);
    if window_len == 0 {
        return Vec::new();
    }
    let start = if row_count > window_len && window.sample_count > 1 {
        (window.sample_pos as u64 * (row_count - window_len)) / (window.sample_count as u64 - 1)
    } else {
        0
    };
    let end = start + window_len;

    let sealed_physical = storage_schema(&sealed_schema);
    let mut matched_targets: Vec<(&str, arrow::datatypes::FieldRef)> = Vec::new();
    for target in targets {
        let matched = target
            .field_id
            .as_deref()
            .and_then(|id| {
                sealed_physical.fields().iter().find(|field| {
                    field.metadata().get(PARQUET_FIELD_ID).map(String::as_str) == Some(id)
                })
            })
            .or_else(|| {
                sealed_physical
                    .fields()
                    .iter()
                    .find(|field| field.name() == &target.target_name)
            });
        if let Some(field) = matched
            && matches!(
                field.data_type(),
                DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
            )
        {
            matched_targets.push((target.target_name.as_str(), Arc::clone(field)));
        }
    }
    if matched_targets.is_empty() {
        return Vec::new();
    }

    let source_names: Vec<&str> = matched_targets
        .iter()
        .map(|(_, field)| field.name().as_str())
        .collect();
    let Ok(projection) = vortex::expr::select(source_names, vortex::expr::root())
        .bind(vxf.dtype())
        .and_then(|expr| expr.optimize_recursive())
    else {
        return Vec::new();
    };
    let Ok(layout_reader) = vxf.layout_reader() else {
        return Vec::new();
    };
    let projected_schema = Arc::new(Schema::new(
        matched_targets
            .iter()
            .map(|(_, field)| Arc::clone(field))
            .collect::<Vec<_>>(),
    ));
    let arrow_session = session.clone();
    let Ok(mut stream) = ScanBuilder::new(session, layout_reader)
        .with_projection(projection)
        .with_row_range(start..end)
        .into_array_stream()
    else {
        return Vec::new();
    };

    let mut per_col: Vec<(String, Vec<String>, usize)> = matched_targets
        .iter()
        .map(|(target_name, _)| ((*target_name).to_owned(), Vec::new(), 0usize))
        .collect();

    while let Some(Some(chunk_res)) = cancel.run_until_cancelled(stream.next()).await {
        let Ok(array) = chunk_res else {
            break;
        };
        let Ok(batch) = vortex_array_to_batch(array, &projected_schema, &arrow_session) else {
            break;
        };
        let mut all_full = true;
        for (idx, (_, samples, bytes)) in per_col.iter_mut().enumerate() {
            collect_utf8_samples(
                batch.column(idx),
                projected_schema.field(idx).data_type(),
                samples,
                bytes,
                window.per_file_byte_cap,
            );
            if *bytes < window.per_file_byte_cap {
                all_full = false;
            }
        }
        if all_full {
            break;
        }
    }

    per_col
        .into_iter()
        .filter(|(_, samples, _)| !samples.is_empty())
        .map(|(name, samples, _)| (name, samples))
        .collect()
}

/// Pre-trains one table-scoped [`SharedOnPairParsers`] across all `.vortex`
/// data files in `table`'s `PROMOTION_BRANCH` snapshot (falling back to
/// `fallback_files` when the snapshot is absent or cannot be enumerated), so
/// every `BinPack` compaction plan for that table shares identical `OnPair`
/// dictionaries across all output files.
pub(super) async fn pretrain_table_onpair_parsers(
    table: &Table,
    fallback_files: &[iceberg::scan::FileScanTask],
    tenant: DataTenantId,
    sample_concurrency: usize,
    cancel: &CancellationToken,
) -> Arc<SharedOnPairParsers> {
    if cancel.is_cancelled() {
        return Arc::new(SharedOnPairParsers::new());
    }
    let Ok(target_schema) =
        iceberg::arrow::schema_to_arrow_schema(table.metadata().current_schema())
    else {
        return Arc::new(SharedOnPairParsers::new());
    };
    let physical_schema = storage_schema(&target_schema);

    let snapshot_files: Vec<iceberg::scan::FileScanTask> = if let Some(snapshot) = table
        .metadata()
        .snapshot_for_ref(crate::forge::scribe_promotion::PROMOTION_BRANCH)
        && let Ok(scan) = table.scan().snapshot_id(snapshot.snapshot_id()).build()
        && let Some(Ok(stream)) = cancel.run_until_cancelled(scan.plan_files()).await
    {
        // Bounded O(ONPAIR_STRATIFIED_MAX_FILES) deterministic Algorithm R
        // reservoir so tables with tens of thousands of files never allocate
        // an unbounded FileScanTask Vec during pre-training.
        let mut files = Vec::with_capacity(ONPAIR_STRATIFIED_MAX_FILES);
        let mut seen: usize = 0;
        let mut lcg: u64 = 0x9E37_79B9_7F4A_7C15;
        futures_util::pin_mut!(stream);
        while let Some(Some(task_res)) = cancel.run_until_cancelled(stream.next()).await {
            if let Ok(task) = task_res
                && task.data_file_path.ends_with(".vortex")
            {
                seen += 1;
                if files.len() < ONPAIR_STRATIFIED_MAX_FILES {
                    files.push(task);
                } else {
                    lcg = lcg.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    let slot = usize::try_from(lcg % (seen as u64)).unwrap_or(0);
                    if slot < ONPAIR_STRATIFIED_MAX_FILES {
                        files[slot] = task;
                    }
                }
            }
        }
        files
    } else {
        Vec::new()
    };

    let files = if snapshot_files.is_empty() {
        fallback_files
    } else {
        snapshot_files.as_slice()
    };
    pretrain_shared_onpair_parsers(
        table.file_io(),
        files,
        &physical_schema,
        tenant,
        sample_concurrency,
        cancel,
    )
    .await
}

/// Runs a stratified reservoir sample across up to [`ONPAIR_STRATIFIED_MAX_FILES`]
/// evenly-strided input Vortex files to pre-train one shared
/// [`vortex_onpair::Parser`] per top-level UTF-8 column before any writer
/// worker starts.
///
/// Sampling uniformly across the entire plan prevents single-domain/single-key
/// dictionary overfit while ensuring every output file in the compaction job
/// shares byte-identical OnPair dictionaries and token codes.
async fn pretrain_shared_onpair_parsers(
    file_io: &iceberg::io::FileIO,
    data_files: &[iceberg::scan::FileScanTask],
    physical_schema: &Schema,
    tenant: DataTenantId,
    sample_concurrency: usize,
    cancel: &CancellationToken,
) -> Arc<SharedOnPairParsers> {
    let shared = Arc::new(SharedOnPairParsers::new());
    if data_files.is_empty() || cancel.is_cancelled() {
        return shared;
    }

    let targets: Vec<Utf8SampleTarget> = physical_schema
        .fields()
        .iter()
        .filter(|field| {
            matches!(
                field.data_type(),
                DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
            )
        })
        .map(|field| Utf8SampleTarget {
            target_name: field.name().clone(),
            field_id: field.metadata().get(PARQUET_FIELD_ID).cloned(),
        })
        .collect();
    if targets.is_empty() {
        return shared;
    }

    let indices = stratified_file_indices(data_files.len(), ONPAIR_STRATIFIED_MAX_FILES);
    let sample_count = indices.len();
    let per_file_byte_cap = (SHARED_ONPAIR_TRAINING_BYTES / sample_count.max(1))
        .max(ONPAIR_STRATIFIED_MIN_BYTES_PER_FILE);
    let concurrency = sample_concurrency.clamp(1, 8);

    // `buffered` runs up to `concurrency` file reads in parallel while yielding
    // samples in deterministic file order.
    let per_file_results: Vec<Vec<(String, Vec<String>)>> =
        futures_util::stream::iter(indices.into_iter().enumerate())
            .map(|(sample_pos, idx)| {
                sample_one_vortex_file(
                    file_io,
                    &data_files[idx],
                    &targets,
                    tenant,
                    SampleWindow {
                        sample_pos,
                        sample_count,
                        per_file_byte_cap,
                    },
                    cancel,
                )
            })
            .buffered(concurrency)
            .collect()
            .await;

    if cancel.is_cancelled() {
        return shared;
    }

    let mut combined: HashMap<String, (Vec<String>, usize)> = HashMap::with_capacity(targets.len());
    for file_samples in per_file_results {
        for (col_name, col_values) in file_samples {
            let (dest, total_bytes) = combined.entry(col_name).or_default();
            for val in col_values {
                let remaining = SHARED_ONPAIR_TRAINING_BYTES.saturating_sub(*total_bytes);
                if val.is_empty() || val.len() > remaining {
                    continue;
                }
                *total_bytes = total_bytes.saturating_add(val.len());
                dest.push(val);
                if *total_bytes >= SHARED_ONPAIR_TRAINING_BYTES {
                    break;
                }
            }
        }
    }

    if combined.is_empty() {
        return shared;
    }

    let shared_for_train = Arc::clone(&shared);
    let cancel_for_train = cancel.clone();
    let _ = tokio::task::spawn_blocking(move || {
        for (col_name, (samples, _)) in combined {
            if cancel_for_train.is_cancelled() {
                break;
            }
            shared_for_train.pretrain_column(&col_name, &samples);
        }
    })
    .await;

    shared
}

/// Precomputed recursive value-alignment plan matching nested Iceberg fields
/// strictly by `PARQUET:field_id` rather than Arrow field name or ordinal
/// position.
enum ArrayAlignmentPlan {
    /// Source and target Arrow `DataType`s (including nested field IDs, names,
    /// types, and nullability) already match identically; zero-copy clone.
    Copy,
    /// Leaf or non-nested type conversion delegated to `arrow::compute::cast`.
    Cast {
        /// Target Arrow data type to cast into.
        target_type: DataType,
    },
    /// Recursive Iceberg field-ID alignment for `DataType::Struct`.
    Struct {
        /// Target Arrow child fields in output order.
        target_fields: arrow::datatypes::Fields,
        /// Per-target-child alignment step.
        children: Vec<StructChildAlignment>,
    },
    /// Recursive alignment for `DataType::List`.
    List {
        /// Target element field metadata and type.
        target_field: arrow::datatypes::FieldRef,
        /// Alignment plan for list element values.
        element: Box<ArrayAlignmentPlan>,
    },
    /// Recursive alignment for `DataType::LargeList`.
    LargeList {
        /// Target element field metadata and type.
        target_field: arrow::datatypes::FieldRef,
        /// Alignment plan for large-list element values.
        element: Box<ArrayAlignmentPlan>,
    },
    /// Recursive alignment for `DataType::FixedSizeList`.
    FixedSizeList {
        /// Target element field metadata and type.
        target_field: arrow::datatypes::FieldRef,
        /// Fixed element count per list entry.
        size: i32,
        /// Alignment plan for fixed-size list element values.
        element: Box<ArrayAlignmentPlan>,
    },
    /// Recursive alignment for `DataType::Map`.
    Map {
        /// Target entries struct field metadata and type.
        target_entries_field: arrow::datatypes::FieldRef,
        /// Whether map keys are declared ordered.
        ordered: bool,
        /// Alignment plan for the underlying entries `StructArray`.
        entries: Box<ArrayAlignmentPlan>,
    },
}

/// Alignment step for one child field inside a `DataType::Struct`.
enum StructChildAlignment {
    /// Source child exists at `source_idx` and is aligned via `plan`.
    Field {
        /// Index of the matched child column in the source `StructArray`.
        source_idx: usize,
        /// Recursive alignment plan for that child array.
        plan: ArrayAlignmentPlan,
    },
    /// Target child is absent from the source struct; synthesize a typed null array.
    Null {
        /// Target Arrow data type for the synthesized null child array.
        target_type: DataType,
    },
}

impl ArrayAlignmentPlan {
    /// Precomputes the recursive field-ID alignment plan from `source_type` to
    /// `target_type`.
    fn build(source_type: &DataType, target_type: &DataType) -> Self {
        if source_type == target_type {
            return Self::Copy;
        }
        match (source_type, target_type) {
            (DataType::Struct(src_fields), DataType::Struct(tgt_fields)) => {
                let mut by_field_id: HashMap<&str, usize> =
                    HashMap::with_capacity(src_fields.len());
                for (idx, field) in src_fields.iter().enumerate() {
                    if let Some(id) = field.metadata().get(PARQUET_FIELD_ID) {
                        by_field_id.insert(id.as_str(), idx);
                    }
                }
                let mut children = Vec::with_capacity(tgt_fields.len());
                for tgt_field in tgt_fields {
                    let source_idx = match tgt_field.metadata().get(PARQUET_FIELD_ID) {
                        Some(id) => by_field_id.get(id.as_str()).copied(),
                        None => src_fields.iter().position(|src_field| {
                            src_field.name() == tgt_field.name()
                                && !src_field.metadata().contains_key(PARQUET_FIELD_ID)
                        }),
                    };
                    match source_idx {
                        Some(idx) => children.push(StructChildAlignment::Field {
                            source_idx: idx,
                            plan: Self::build(src_fields[idx].data_type(), tgt_field.data_type()),
                        }),
                        None => children.push(StructChildAlignment::Null {
                            target_type: tgt_field.data_type().clone(),
                        }),
                    }
                }
                Self::Struct {
                    target_fields: tgt_fields.clone(),
                    children,
                }
            }
            (DataType::List(src_elem), DataType::List(tgt_elem)) => Self::List {
                target_field: Arc::clone(tgt_elem),
                element: Box::new(Self::build(src_elem.data_type(), tgt_elem.data_type())),
            },
            (DataType::LargeList(src_elem), DataType::LargeList(tgt_elem)) => Self::LargeList {
                target_field: Arc::clone(tgt_elem),
                element: Box::new(Self::build(src_elem.data_type(), tgt_elem.data_type())),
            },
            (
                DataType::FixedSizeList(src_elem, src_size),
                DataType::FixedSizeList(tgt_elem, tgt_size),
            ) if src_size == tgt_size => Self::FixedSizeList {
                target_field: Arc::clone(tgt_elem),
                size: *tgt_size,
                element: Box::new(Self::build(src_elem.data_type(), tgt_elem.data_type())),
            },
            (DataType::Map(src_entries, _), DataType::Map(tgt_entries, ordered)) => Self::Map {
                target_entries_field: Arc::clone(tgt_entries),
                ordered: *ordered,
                entries: Box::new(Self::build(
                    src_entries.data_type(),
                    tgt_entries.data_type(),
                )),
            },
            _ => Self::Cast {
                target_type: target_type.clone(),
            },
        }
    }

    /// Applies this recursive alignment plan to `array`, preserving parent
    /// validity buffers on all nested containers.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` error when leaf casting or nested Arrow array
    /// construction fails.
    fn apply(&self, array: &ArrayRef) -> datafusion::error::Result<ArrayRef> {
        match self {
            Self::Copy => Ok(Arc::clone(array)),
            Self::Cast { target_type } => {
                arrow::compute::cast(array, target_type).map_err(Into::into)
            }
            Self::Struct {
                target_fields,
                children,
            } => {
                let struct_arr = array.as_struct();
                if target_fields.is_empty() {
                    return Ok(Arc::new(arrow::array::StructArray::new_empty_fields(
                        struct_arr.len(),
                        struct_arr.nulls().cloned(),
                    )));
                }
                let mut aligned_children = Vec::with_capacity(children.len());
                for child in children {
                    match child {
                        StructChildAlignment::Field { source_idx, plan } => {
                            aligned_children.push(plan.apply(struct_arr.column(*source_idx))?);
                        }
                        StructChildAlignment::Null { target_type } => {
                            aligned_children.push(new_null_array(target_type, struct_arr.len()));
                        }
                    }
                }
                let aligned = arrow::array::StructArray::try_new(
                    target_fields.clone(),
                    aligned_children,
                    struct_arr.nulls().cloned(),
                )?;
                Ok(Arc::new(aligned))
            }
            Self::List {
                target_field,
                element,
            } => {
                let list_arr = array.as_list::<i32>();
                let values = element.apply(list_arr.values())?;
                let aligned = arrow::array::ListArray::try_new(
                    Arc::clone(target_field),
                    list_arr.offsets().clone(),
                    values,
                    list_arr.nulls().cloned(),
                )?;
                Ok(Arc::new(aligned))
            }
            Self::LargeList {
                target_field,
                element,
            } => {
                let list_arr = array.as_list::<i64>();
                let values = element.apply(list_arr.values())?;
                let aligned = arrow::array::LargeListArray::try_new(
                    Arc::clone(target_field),
                    list_arr.offsets().clone(),
                    values,
                    list_arr.nulls().cloned(),
                )?;
                Ok(Arc::new(aligned))
            }
            Self::FixedSizeList {
                target_field,
                size,
                element,
            } => {
                let list_arr = array.as_fixed_size_list();
                let values = element.apply(list_arr.values())?;
                let aligned = arrow::array::FixedSizeListArray::try_new(
                    Arc::clone(target_field),
                    *size,
                    values,
                    list_arr.nulls().cloned(),
                )?;
                Ok(Arc::new(aligned))
            }
            Self::Map {
                target_entries_field,
                ordered,
                entries,
            } => {
                let map_arr = array.as_map();
                let entries_arr: ArrayRef = Arc::new(map_arr.entries().clone());
                let aligned_entries = entries.apply(&entries_arr)?;
                let entries_struct = aligned_entries.as_struct().clone();
                let aligned = arrow::array::MapArray::try_new(
                    Arc::clone(target_entries_field),
                    map_arr.offsets().clone(),
                    entries_struct,
                    map_arr.nulls().cloned(),
                    *ordered,
                )?;
                Ok(Arc::new(aligned))
            }
        }
    }
}

/// Per-column mapping step precomputed once per input file by
/// [`SchemaAlignmentPlan`] so hot-path batch alignment avoids per-batch
/// `HashMap` lookups and string allocations.
enum ColumnAlignmentStep {
    /// Iceberg v3 `_row_id` column resolved from `source_idx` or synthesized.
    RowId {
        /// Optional source column index when `_row_id` was materialized.
        source_idx: Option<usize>,
    },
    /// Iceberg v3 `_last_updated_sequence_number` resolved or synthesized.
    LastUpdatedSeq {
        /// Optional source column index when sequence number was materialized.
        source_idx: Option<usize>,
    },
    /// Matched source column aligned recursively by field ID or leaf cast.
    Transform {
        /// Source column index in the decoded input batch.
        source_idx: usize,
        /// Recursive array alignment plan for that column.
        plan: ArrayAlignmentPlan,
    },
    /// Target column absent in source file; emit typed null array.
    Null {
        /// Target Arrow data type for the synthesized null column.
        target_type: DataType,
    },
}

/// Precomputed per-file column alignment plan matching `source_schema` to
/// `target_schema` strictly by Iceberg field ID (`PARQUET:field_id`) across
/// top-level and nested struct/list/map fields.
struct SchemaAlignmentPlan {
    /// Target Arrow schema emitted for every aligned batch.
    target_schema: SchemaRef,
    /// Ordered alignment step for each field in `target_schema`.
    steps: Vec<ColumnAlignmentStep>,
}

impl SchemaAlignmentPlan {
    /// Builds a precomputed recursive alignment plan from `source_schema` to
    /// `target_schema`.
    fn new(source_schema: &Schema, target_schema: &SchemaRef, preserve_row_lineage: bool) -> Self {
        let mut by_field_id: HashMap<&str, usize> =
            HashMap::with_capacity(source_schema.fields().len());
        for (idx, field) in source_schema.fields().iter().enumerate() {
            if let Some(id) = field.metadata().get(PARQUET_FIELD_ID) {
                by_field_id.insert(id.as_str(), idx);
            }
        }

        let row_id_key = RESERVED_FIELD_ID_ROW_ID.to_string();
        let seq_num_key = RESERVED_FIELD_ID_LAST_UPDATED_SEQUENCE_NUMBER.to_string();

        let mut steps = Vec::with_capacity(target_schema.fields().len());
        for target_field in target_schema.fields() {
            let target_id = target_field.metadata().get(PARQUET_FIELD_ID);
            let source_idx = match target_id {
                Some(id) => by_field_id.get(id.as_str()).copied(),
                None => source_schema
                    .index_of(target_field.name())
                    .ok()
                    .filter(|&idx| {
                        !source_schema
                            .field(idx)
                            .metadata()
                            .contains_key(PARQUET_FIELD_ID)
                    }),
            };

            if preserve_row_lineage {
                if target_id.is_some_and(|id| id == &row_id_key) {
                    steps.push(ColumnAlignmentStep::RowId { source_idx });
                    continue;
                }
                if target_id.is_some_and(|id| id == &seq_num_key) {
                    steps.push(ColumnAlignmentStep::LastUpdatedSeq { source_idx });
                    continue;
                }
            }

            let step = match source_idx {
                Some(idx) => ColumnAlignmentStep::Transform {
                    source_idx: idx,
                    plan: ArrayAlignmentPlan::build(
                        source_schema.field(idx).data_type(),
                        target_field.data_type(),
                    ),
                },
                None => ColumnAlignmentStep::Null {
                    target_type: target_field.data_type().clone(),
                },
            };
            steps.push(step);
        }

        Self {
            target_schema: Arc::clone(target_schema),
            steps,
        }
    }

    /// Applies this alignment plan to `batch`, synthesizing Iceberg v3 row
    /// lineage when `lineage` is `Some`.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` error when lineage synthesis is planned without
    /// a `RowLineageContext`, or when recursive alignment, casting, lineage
    /// arithmetic, or `RecordBatch` construction fails.
    fn apply(
        &self,
        batch: &RecordBatch,
        lineage: Option<RowLineageContext>,
    ) -> datafusion::error::Result<RecordBatch> {
        let mut columns: Vec<ArrayRef> = Vec::with_capacity(self.steps.len());
        for step in &self.steps {
            match step {
                ColumnAlignmentStep::RowId { source_idx } => {
                    let ctx = lineage.ok_or_else(|| {
                        datafusion::error::DataFusionError::Internal(
                            "RowId alignment step requires RowLineageContext".to_owned(),
                        )
                    })?;
                    columns.push(resolve_row_id_column(
                        source_idx.map(|idx| batch.column(idx)),
                        batch.num_rows(),
                        ctx,
                    )?);
                }
                ColumnAlignmentStep::LastUpdatedSeq { source_idx } => {
                    let ctx = lineage.ok_or_else(|| {
                        datafusion::error::DataFusionError::Internal(
                            "LastUpdatedSeq alignment step requires RowLineageContext".to_owned(),
                        )
                    })?;
                    columns.push(resolve_last_updated_seq_column(
                        source_idx.map(|idx| batch.column(idx)),
                        batch.num_rows(),
                        ctx,
                    )?);
                }
                ColumnAlignmentStep::Transform { source_idx, plan } => {
                    columns.push(plan.apply(batch.column(*source_idx))?);
                }
                ColumnAlignmentStep::Null { target_type } => {
                    columns.push(new_null_array(target_type, batch.num_rows()));
                }
            }
        }
        RecordBatch::try_new(Arc::clone(&self.target_schema), columns).map_err(Into::into)
    }
}

/// Resolves the Iceberg v3 `_row_id` column for one batch: keeps materialized
/// non-null values from `source_col` and synthesizes `first_row_id + row_pos`
/// wherever absent or null.
///
/// # Errors
///
/// Returns a `DataFusion` error when `source_col` cannot be cast to `Int64` or
/// `first_row_id + row_pos` overflows `i64`.
fn resolve_row_id_column(
    source_col: Option<&ArrayRef>,
    num_rows: usize,
    ctx: RowLineageContext,
) -> datafusion::error::Result<ArrayRef> {
    let existing = match source_col {
        Some(col) if col.data_type() == &DataType::Int64 => Some(Arc::clone(col)),
        Some(col) => Some(arrow::compute::cast(col, &DataType::Int64)?),
        None => None,
    };
    if let Some(existing_arr) = existing {
        let arr = existing_arr.as_primitive::<Int64Type>();
        if arr.null_count() == 0 {
            return Ok(existing_arr);
        }
        let mut values: Vec<Option<i64>> = Vec::with_capacity(num_rows);
        for row in 0..num_rows {
            if !arr.is_null(row) {
                values.push(Some(arr.value(row)));
                continue;
            }
            let inherited = match ctx.first_row_id {
                Some(base) => {
                    let offset = i64::try_from(row).map_err(|_| {
                        datafusion::error::DataFusionError::Execution(
                            "row ordinal exceeds i64".to_owned(),
                        )
                    })?;
                    let pos = ctx.batch_start_row.checked_add(offset).ok_or_else(|| {
                        datafusion::error::DataFusionError::Execution(
                            "file row position overflowed i64".to_owned(),
                        )
                    })?;
                    let row_id = base.checked_add(pos).ok_or_else(|| {
                        datafusion::error::DataFusionError::Execution(
                            "synthesized _row_id overflowed i64".to_owned(),
                        )
                    })?;
                    Some(row_id)
                }
                None => None,
            };
            values.push(inherited);
        }
        return Ok(Arc::new(Int64Array::from(values)));
    }

    match ctx.first_row_id {
        Some(base) => {
            if num_rows == 0 {
                return Ok(Arc::new(Int64Array::from(Vec::<i64>::new())));
            }
            let start = base.checked_add(ctx.batch_start_row).ok_or_else(|| {
                datafusion::error::DataFusionError::Execution(
                    "synthesized _row_id overflowed i64".to_owned(),
                )
            })?;
            let span = i64::try_from(num_rows - 1).map_err(|_| {
                datafusion::error::DataFusionError::Execution("row ordinal exceeds i64".to_owned())
            })?;
            let end = start.checked_add(span).ok_or_else(|| {
                datafusion::error::DataFusionError::Execution(
                    "synthesized _row_id overflowed i64".to_owned(),
                )
            })?;
            Ok(Arc::new(Int64Array::from_iter_values(start..=end)))
        }
        None => Ok(new_null_array(&DataType::Int64, num_rows)),
    }
}

/// Resolves the Iceberg v3 `_last_updated_sequence_number` column for one
/// batch: keeps materialized non-null values from `source_col` and synthesizes
/// `data_sequence_number` wherever absent or null.
///
/// # Errors
///
/// Returns a `DataFusion` error when `source_col` cannot be cast to `Int64`.
fn resolve_last_updated_seq_column(
    source_col: Option<&ArrayRef>,
    num_rows: usize,
    ctx: RowLineageContext,
) -> datafusion::error::Result<ArrayRef> {
    let existing = match source_col {
        Some(col) if col.data_type() == &DataType::Int64 => Some(Arc::clone(col)),
        Some(col) => Some(arrow::compute::cast(col, &DataType::Int64)?),
        None => None,
    };
    if let Some(existing_arr) = existing {
        let arr = existing_arr.as_primitive::<Int64Type>();
        if arr.null_count() == 0 {
            return Ok(existing_arr);
        }
        let mut values: Vec<Option<i64>> = Vec::with_capacity(num_rows);
        for row in 0..num_rows {
            if arr.is_null(row) {
                values.push(ctx.data_sequence_number);
            } else {
                values.push(Some(arr.value(row)));
            }
        }
        return Ok(Arc::new(Int64Array::from(values)));
    }

    match ctx.data_sequence_number {
        Some(seq) => Ok(Arc::new(Int64Array::from_value(seq, num_rows))),
        None => Ok(new_null_array(&DataType::Int64, num_rows)),
    }
}

/// Wraps an unexpected Forge rewrite detail in [`ForgeError::Catalog`].
fn catalog_unexpected(detail: String) -> ForgeError {
    ForgeError::Catalog(iceberg::Error::new(iceberg::ErrorKind::Unexpected, detail))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use arrow::array::{Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray};
    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
    use iceberg::TableIdent;
    use iceberg::io::{FileIOBuilder, LocalFsStorageFactory};
    use iceberg::metadata_columns::{
        RESERVED_COL_NAME_LAST_UPDATED_SEQUENCE_NUMBER, RESERVED_COL_NAME_ROW_ID,
    };
    use iceberg::scan::FileScanTask;
    use iceberg::spec::{
        DataFileFormat, FormatVersion, Literal, NestedField, NullOrder, PrimitiveLiteral,
        PrimitiveType, Schema as IcebergSchema, SortDirection, SortField, SortOrder, Struct,
        TableMetadataBuilder, Transform, Type, UnboundPartitionSpec,
    };
    use iceberg::table::Table;
    use iceberg_compaction_core::compaction::CompactionPlan;
    use iceberg_compaction_core::file_selection::FileGroup;
    use iceberg_compaction_core::managed::{
        AttemptId, ManagedExecutionContext, OutputIdentity, RewriteEvent, RewriteObserver,
        SpillLease,
    };
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;
    use vortex::file::OpenOptionsSessionExt;
    use vortex::layout::scan::scan_builder::ScanBuilder;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::vala::ids::TableVersion;

    use super::*;
    use crate::forge::managed::observer::ForgeRewriteObserver;
    use crate::resources::{BifrostRole, BifrostRuntimeResources};

    /// Builds a local filesystem [`FileIO`] rooted at the host filesystem.
    fn local_file_io() -> iceberg::io::FileIO {
        FileIOBuilder::new(Arc::new(LocalFsStorageFactory)).build()
    }

    /// Generates one valid test tenant identifier.
    fn test_tenant() -> DataTenantId {
        DataTenantId::new(Uuid::now_v7()).expect("test tenant")
    }

    /// Writes one sealed `.vortex` file to `path` and returns its byte length.
    fn write_vortex_fixture(
        path: &Path,
        batch: &RecordBatch,
        tenant: DataTenantId,
        object_identity: &str,
    ) -> u64 {
        let file = std::fs::File::create(path).expect("create fixture file");
        let mut writer = BifrostVortexWriter::try_new(file, &batch.schema(), object_identity, &[])
            .expect("open BifrostVortexWriter");
        writer.write(batch).expect("write fixture batch");
        let (_summary, _seal, mut file) = writer.finish(tenant, None).expect("finish fixture");
        file.flush().expect("flush fixture");
        std::fs::metadata(path).expect("stat fixture").len()
    }

    /// Reads every row from a sealed `.vortex` file on local disk.
    async fn read_vortex_batches(path: &str, tenant: DataTenantId) -> Vec<RecordBatch> {
        let file_io = local_file_io();
        let input = file_io.new_input(path).expect("new_input");
        let size = input.metadata().await.expect("metadata").size;
        let reader: Arc<dyn FileRead> = Arc::from(input.reader().await.expect("reader"));
        let read_at: Arc<dyn VortexReadAt> = Arc::new(FileIoReadAt {
            reader,
            size,
            uri: Arc::from(path),
        });
        let session = bifrost_session(laned_vortex_runtime());
        let vxf = session
            .open_options()
            .with_file_size(size)
            .include_metadata()
            .open_read(read_at)
            .await
            .expect("open vortex file");
        let sealed_schema = VortexSeal::read_schema(&vxf, tenant).expect("read seal");
        let sealed_physical = storage_schema(&sealed_schema);
        let layout_reader = vxf.layout_reader().expect("layout_reader");
        let arrow_session = session.clone();
        ScanBuilder::new(session, layout_reader)
            .with_ordered(true)
            .into_array_stream()
            .expect("array stream")
            .map(move |chunk| {
                let array = chunk.expect("decode chunk");
                vortex_array_to_batch(array, &sealed_physical, &arrow_session).expect("to batch")
            })
            .collect()
            .await
    }

    /// Builds a [`ManagedExecutionContext`] wired to a charged scratch ledger and `observer`.
    fn test_managed_context(
        attempt_id: Uuid,
        cancel: &CancellationToken,
        observer: Arc<dyn RewriteObserver>,
        spill_root: &Path,
        scratch_budget_bytes: u64,
    ) -> (
        Arc<ManagedExecutionContext>,
        crate::resources::ForgeResources,
    ) {
        let roles = BifrostRuntimeResources::composed_for_test(
            64 * 1024 * 1024,
            scratch_budget_bytes,
            [BifrostRole::Forge],
        );
        let forge = roles.forge().expect("Forge capability");
        let (factory, _) = crate::oracle::spill::charged_spill_factory(
            spill_root,
            datafusion::execution::disk_manager::DEFAULT_MAX_TEMP_DIRECTORY_SIZE,
            forge.scratch(),
        )
        .expect("charged spill factory");
        let spill = SpillLease::new(spill_root)
            .expect("spill lease")
            .with_temp_file_factory(factory);
        let context = ManagedExecutionContext::builder()
            .with_attempt_id(AttemptId::from_uuid(attempt_id))
            .with_cancellation(cancel.clone())
            .with_observer(observer)
            .with_memory_pool(forge.rewrite_memory_pool())
            .with_spill_lease(spill)
            .build()
            .expect("managed context");
        (context, forge)
    }

    /// Builds a [`ForgeTablePolicy`] for unit-testing `rewrite_vortex_plan`.
    fn test_policy(table: &Table, target_file_size_bytes: u64) -> ForgeTablePolicy {
        let metadata = table.metadata();
        ForgeTablePolicy {
            target_file_size_bytes,
            row_group_target_bytes: 512 * 1024,
            small_file_threshold_bytes: target_file_size_bytes / 2,
            max_plan_parallelism: MAX_OPEN_PARTITION_WRITERS,
            schema_id: metadata.current_schema_id(),
            partition_spec_id: metadata.default_partition_spec_id(),
            sort_order_id: i32::try_from(metadata.default_sort_order_id()).expect("sort_order_id"),
            table_version: TableVersion::INITIAL,
            data_location: crate::catalog::layout::forge_data_location(
                metadata.location(),
                TableVersion::INITIAL,
            ),
        }
    }

    /// Builds one [`FileScanTask`] pointing at a local Vortex fixture.
    fn vortex_scan_task(
        path: String,
        length: u64,
        schema: iceberg::spec::SchemaRef,
        partition: Option<Struct>,
        partition_spec: Option<iceberg::spec::PartitionSpecRef>,
        first_row_id: Option<i64>,
        data_sequence_number: Option<i64>,
    ) -> FileScanTask {
        FileScanTask {
            file_size_in_bytes: length,
            start: 0,
            length,
            record_count: None,
            first_row_id,
            data_sequence_number,
            data_file_path: path,
            data_file_format: DataFileFormat::Vortex,
            schema,
            project_field_ids: Vec::new(),
            predicate: None,
            deletes: Vec::new(),
            sequence_number: data_sequence_number.unwrap_or(0),
            file_sequence_number: data_sequence_number,
            partition,
            partition_spec,
            name_mapping: None,
            unified_partition_type: None,
            case_sensitive: true,
            key_metadata: None,
        }
    }

    /// Renaming `a` (ID 2) to `b` (ID 2) and adding a new nullable
    /// `a` (ID 3) must preserve historical `b` values and emit nulls for new `a`.
    #[tokio::test]
    async fn vortex_rewrite_schema_alignment_matches_id_only_on_rename_and_readd() {
        let dir = tempfile::tempdir().expect("tempdir");
        let spill = tempfile::tempdir().expect("spill");
        let tenant = test_tenant();
        let attempt_id = Uuid::now_v7();

        // Original file schema: ts (id 1), a (id 2).
        let old_arrow = Arc::new(Schema::new(vec![
            Field::new(
                "ts",
                DataType::Timestamp(TimeUnit::Microsecond, None),
                false,
            )
            .with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                "1".to_owned(),
            )])),
            Field::new("a", DataType::Utf8, true).with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                "2".to_owned(),
            )])),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&old_arrow),
            vec![
                Arc::new(TimestampMicrosecondArray::from(vec![
                    1_700_000_000_000_000_i64,
                ])),
                Arc::new(StringArray::from(vec![Some("historical_a")])),
            ],
        )
        .expect("old batch");
        let input_path = dir.path().join("input.vortex");
        let input_uri = input_path.to_string_lossy().into_owned();
        let len = write_vortex_fixture(&input_path, &batch, tenant, &input_uri);

        // Evolved table schema: ts (id 1), b (id 2, renamed from a), a (id 3, newly added).
        let evolved_schema = IcebergSchema::builder()
            .with_schema_id(1)
            .with_fields(vec![
                Arc::new(NestedField::required(
                    1,
                    "ts",
                    Type::Primitive(PrimitiveType::Timestamp),
                )),
                Arc::new(NestedField::optional(
                    2,
                    "b",
                    Type::Primitive(PrimitiveType::String),
                )),
                Arc::new(NestedField::optional(
                    3,
                    "a",
                    Type::Primitive(PrimitiveType::String),
                )),
            ])
            .build()
            .expect("evolved schema");

        let metadata = TableMetadataBuilder::new(
            evolved_schema,
            UnboundPartitionSpec::builder().build(),
            SortOrder::unsorted_order(),
            dir.path().to_string_lossy().into_owned(),
            FormatVersion::V2,
            HashMap::new(),
        )
        .expect("metadata builder")
        .build()
        .expect("metadata")
        .metadata;

        let table = Table::builder()
            .file_io(local_file_io())
            .metadata(metadata)
            .identifier(TableIdent::from_strs(["ns", "tbl"]).expect("ident"))
            .readonly(true)
            .runtime(iceberg::Runtime::current())
            .disable_cache()
            .build()
            .expect("table");

        let plan = CompactionPlan::new(
            FileGroup::new(vec![vortex_scan_task(
                input_uri,
                len,
                table.metadata().current_schema().clone(),
                None,
                None,
                None,
                None,
            )]),
            "main",
            1,
        );
        let policy = test_policy(&table, 64 * 1024 * 1024);
        let observer = Arc::new(ForgeRewriteObserver::new());
        let cancel = CancellationToken::new();
        let (context, _forge) = test_managed_context(
            attempt_id,
            &cancel,
            Arc::clone(&observer) as Arc<dyn RewriteObserver>,
            spill.path(),
            64 * 1024 * 1024,
        );

        let outputs = rewrite_vortex_plan(VortexRewriteParams {
            plan: &plan,
            table: &table,
            policy: &policy,
            tenant,
            attempt_id,
            context: &context,
            time_column: "ts",
            bloom_columns: &[],
            shared_onpair_parsers: None,
        })
        .await
        .expect("rewrite succeeds");

        assert_eq!(outputs.len(), 1);
        let batches = read_vortex_batches(outputs[0].file_path(), tenant).await;
        assert_eq!(batches.len(), 1);
        let b_col = batches[0]
            .column_by_name("b")
            .expect("b column")
            .as_string::<i32>();
        let a_col = batches[0]
            .column_by_name("a")
            .expect("a column")
            .as_string::<i32>();
        assert_eq!(
            b_col.value(0),
            "historical_a",
            "renamed column b must retain historical value"
        );
        assert!(
            a_col.is_null(0),
            "newly added column a must be null, never populated from renamed column"
        );
    }

    /// After evolving from hourly to daily partitioning, compaction
    /// must compute daily partition tuples and fan out rather than relabeling
    /// the first input's hourly tuple with the daily spec ID.
    #[tokio::test]
    async fn vortex_rewrite_computes_evolved_daily_partitions_instead_of_relabeling_hourly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let spill = tempfile::tempdir().expect("spill");
        let tenant = test_tenant();
        let attempt_id = Uuid::now_v7();

        let schema = IcebergSchema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                Arc::new(NestedField::required(
                    1,
                    "ts",
                    Type::Primitive(PrimitiveType::Timestamp),
                )),
                Arc::new(NestedField::required(
                    2,
                    "val",
                    Type::Primitive(PrimitiveType::String),
                )),
            ])
            .build()
            .expect("schema");
        let arrow_schema =
            Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

        // Two hours on 2026-08-29 (day 20694) and one hour on 2026-08-30 (day 20695).
        let day1_hr1: i64 = 1_787_965_200_000_000; // 2026-08-29T01:00:00Z
        let day1_hr14: i64 = 1_788_012_000_000_000; // 2026-08-29T14:00:00Z
        let day2_hr2: i64 = 1_788_055_200_000_000; // 2026-08-30T02:00:00Z

        let batch1 = RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![
                Arc::new(TimestampMicrosecondArray::from(vec![day1_hr1])),
                Arc::new(StringArray::from(vec!["d1_h1"])),
            ],
        )
        .expect("batch1");
        let batch2 = RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![
                Arc::new(TimestampMicrosecondArray::from(vec![day1_hr14, day2_hr2])),
                Arc::new(StringArray::from(vec!["d1_h14", "d2_h2"])),
            ],
        )
        .expect("batch2");

        let p1 = dir.path().join("in1.vortex");
        let p2 = dir.path().join("in2.vortex");
        let u1 = p1.to_string_lossy().into_owned();
        let u2 = p2.to_string_lossy().into_owned();
        let l1 = write_vortex_fixture(&p1, &batch1, tenant, &u1);
        let l2 = write_vortex_fixture(&p2, &batch2, tenant, &u2);

        // Spec 0: hourly; evolve to Spec 1: daily.
        let hourly_spec = UnboundPartitionSpec::builder()
            .with_spec_id(0)
            .add_partition_field(1, "ts_hour", Transform::Hour)
            .expect("hour field")
            .build();
        let daily_spec = UnboundPartitionSpec::builder()
            .with_spec_id(1)
            .add_partition_field(1, "ts_day", Transform::Day)
            .expect("day field")
            .build();

        let metadata = TableMetadataBuilder::new(
            schema.clone(),
            hourly_spec,
            SortOrder::unsorted_order(),
            dir.path().to_string_lossy().into_owned(),
            FormatVersion::V2,
            HashMap::new(),
        )
        .expect("builder")
        .add_partition_spec(daily_spec)
        .expect("add daily spec")
        .set_default_partition_spec(1)
        .expect("set daily default")
        .build()
        .expect("build metadata")
        .metadata;

        let table = Table::builder()
            .file_io(local_file_io())
            .metadata(metadata)
            .identifier(TableIdent::from_strs(["ns", "tbl"]).expect("ident"))
            .readonly(true)
            .runtime(iceberg::Runtime::current())
            .disable_cache()
            .build()
            .expect("table");

        // Inputs carry old hourly partition integers (hours since epoch, ~496_657).
        let old_hourly_tuple = Struct::from_iter([Some(Literal::Primitive(
            PrimitiveLiteral::Int(i32::try_from(day1_hr1 / 3_600_000_000).expect("hour")),
        ))]);
        let plan = CompactionPlan::new(
            FileGroup::new(vec![
                vortex_scan_task(
                    u1,
                    l1,
                    Arc::new(schema.clone()),
                    Some(old_hourly_tuple.clone()),
                    None,
                    None,
                    None,
                ),
                vortex_scan_task(
                    u2,
                    l2,
                    Arc::new(schema),
                    Some(old_hourly_tuple),
                    None,
                    None,
                    None,
                ),
            ]),
            "main",
            1,
        );
        let policy = test_policy(&table, 64 * 1024 * 1024);
        assert_eq!(policy.partition_spec_id, 1);
        let observer = Arc::new(ForgeRewriteObserver::new());
        let cancel = CancellationToken::new();
        let (context, _forge) = test_managed_context(
            attempt_id,
            &cancel,
            Arc::clone(&observer) as Arc<dyn RewriteObserver>,
            spill.path(),
            64 * 1024 * 1024,
        );

        let outputs = rewrite_vortex_plan(VortexRewriteParams {
            plan: &plan,
            table: &table,
            policy: &policy,
            tenant,
            attempt_id,
            context: &context,
            time_column: "ts",
            bloom_columns: &[],
            shared_onpair_parsers: None,
        })
        .await
        .expect("rewrite succeeds");

        assert_eq!(outputs.len(), 2, "must fan out into two daily partitions");
        let expected_day1 = i32::try_from(day1_hr1 / 86_400_000_000).expect("day1");
        let expected_day2 = i32::try_from(day2_hr2 / 86_400_000_000).expect("day2");
        let mut by_day: HashMap<i32, Vec<String>> = HashMap::new();
        for df in &outputs {
            assert_eq!(df.partition_spec_id(), 1);
            let Some(Some(Literal::Primitive(PrimitiveLiteral::Int(day)))) =
                df.partition().fields().first()
            else {
                panic!(
                    "expected daily Int partition value, got {:?}",
                    df.partition()
                );
            };
            let batches = read_vortex_batches(df.file_path(), tenant).await;
            let vals: Vec<String> = batches
                .iter()
                .flat_map(|b| {
                    let arr = b.column_by_name("val").expect("val").as_string::<i32>();
                    (0..arr.len())
                        .map(|i| arr.value(i).to_owned())
                        .collect::<Vec<_>>()
                })
                .collect();
            by_day.insert(*day, vals);
        }
        let mut day1_vals = by_day.remove(&expected_day1).expect("day 1 partition");
        day1_vals.sort();
        assert_eq!(day1_vals, vec!["d1_h1", "d1_h14"]);
        assert_eq!(
            by_day.remove(&expected_day2).expect("day 2 partition"),
            vec!["d2_h2"]
        );
    }

    /// Iceberg v3 row lineage (`_row_id` and
    /// `_last_updated_sequence_number`) must be synthesized from input task
    /// metadata, carried through sorting, and preserved across repeated rewrites.
    #[tokio::test]
    async fn vortex_rewrite_preserves_v3_row_lineage_across_double_compaction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let spill = tempfile::tempdir().expect("spill");
        let tenant = test_tenant();

        let schema = IcebergSchema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                Arc::new(NestedField::required(
                    1,
                    "id",
                    Type::Primitive(PrimitiveType::Long),
                )),
                Arc::new(NestedField::required(
                    2,
                    "ts",
                    Type::Primitive(PrimitiveType::Timestamp),
                )),
            ])
            .build()
            .expect("schema");
        let arrow_schema =
            Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

        let sort_order = SortOrder::builder()
            .with_order_id(1)
            .with_sort_field(
                SortField::builder()
                    .source_id(1)
                    .transform(Transform::Identity)
                    .direction(SortDirection::Ascending)
                    .null_order(NullOrder::First)
                    .build(),
            )
            .build(&schema)
            .expect("sort order");

        let metadata = TableMetadataBuilder::new(
            schema.clone(),
            UnboundPartitionSpec::builder().build(),
            sort_order,
            dir.path().to_string_lossy().into_owned(),
            FormatVersion::V3,
            HashMap::new(),
        )
        .expect("builder")
        .build()
        .expect("metadata")
        .metadata;

        let table = Table::builder()
            .file_io(local_file_io())
            .metadata(metadata)
            .identifier(TableIdent::from_strs(["ns", "v3_tbl"]).expect("ident"))
            .readonly(true)
            .runtime(iceberg::Runtime::current())
            .disable_cache()
            .build()
            .expect("table");

        // File 1: ids [30, 10], first_row_id=100, seq=1 -> (30, 100, 1), (10, 101, 1)
        // File 2: ids [20, 40], first_row_id=200, seq=2 -> (20, 200, 2), (40, 201, 2)
        let b1 = RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![
                Arc::new(Int64Array::from(vec![30, 10])),
                Arc::new(TimestampMicrosecondArray::from(vec![1000, 2000])),
            ],
        )
        .expect("b1");
        let b2 = RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![
                Arc::new(Int64Array::from(vec![20, 40])),
                Arc::new(TimestampMicrosecondArray::from(vec![3000, 4000])),
            ],
        )
        .expect("b2");
        let p1 = dir.path().join("v3_1.vortex");
        let p2 = dir.path().join("v3_2.vortex");
        let u1 = p1.to_string_lossy().into_owned();
        let u2 = p2.to_string_lossy().into_owned();
        let l1 = write_vortex_fixture(&p1, &b1, tenant, &u1);
        let l2 = write_vortex_fixture(&p2, &b2, tenant, &u2);

        let policy = test_policy(&table, 64 * 1024 * 1024);
        let expected = vec![
            (10_i64, 101_i64, 1_i64),
            (20, 200, 2),
            (30, 100, 1),
            (40, 201, 2),
        ];

        // First compaction.
        let attempt1 = Uuid::now_v7();
        let observer1 = Arc::new(ForgeRewriteObserver::new());
        let cancel1 = CancellationToken::new();
        let (ctx1, _f1) = test_managed_context(
            attempt1,
            &cancel1,
            Arc::clone(&observer1) as Arc<dyn RewriteObserver>,
            spill.path(),
            64 * 1024 * 1024,
        );
        let plan1 = CompactionPlan::new(
            FileGroup::new(vec![
                vortex_scan_task(
                    u1,
                    l1,
                    Arc::new(schema.clone()),
                    None,
                    None,
                    Some(100),
                    Some(1),
                ),
                vortex_scan_task(
                    u2,
                    l2,
                    Arc::new(schema.clone()),
                    None,
                    None,
                    Some(200),
                    Some(2),
                ),
            ]),
            "main",
            1,
        );
        let out1 = rewrite_vortex_plan(VortexRewriteParams {
            plan: &plan1,
            table: &table,
            policy: &policy,
            tenant,
            attempt_id: attempt1,
            context: &ctx1,
            time_column: "ts",
            bloom_columns: &[],
            shared_onpair_parsers: None,
        })
        .await
        .expect("first v3 rewrite");
        assert_eq!(out1.len(), 1);

        let read_lineage = |batches: &[RecordBatch]| -> Vec<(i64, i64, i64)> {
            batches
                .iter()
                .flat_map(|b| {
                    let ids = b
                        .column_by_name("id")
                        .expect("id")
                        .as_primitive::<arrow::datatypes::Int64Type>();
                    let row_ids = b
                        .column_by_name(RESERVED_COL_NAME_ROW_ID)
                        .expect("_row_id must be written in v3 output")
                        .as_primitive::<arrow::datatypes::Int64Type>();
                    let seqs = b
                        .column_by_name(RESERVED_COL_NAME_LAST_UPDATED_SEQUENCE_NUMBER)
                        .expect("_last_updated_sequence_number must be written in v3 output")
                        .as_primitive::<arrow::datatypes::Int64Type>();
                    (0..b.num_rows())
                        .map(|i| (ids.value(i), row_ids.value(i), seqs.value(i)))
                        .collect::<Vec<_>>()
                })
                .collect()
        };

        let batches1 = read_vortex_batches(out1[0].file_path(), tenant).await;
        assert_eq!(
            read_lineage(&batches1),
            expected,
            "first compaction must preserve exact v3 lineage"
        );

        // Second compaction with a brand-new manifest first_row_id & sequence number:
        // materialized lineage in the file must win over manifest inheritance.
        let attempt2 = Uuid::now_v7();
        let observer2 = Arc::new(ForgeRewriteObserver::new());
        let cancel2 = CancellationToken::new();
        let (ctx2, _f2) = test_managed_context(
            attempt2,
            &cancel2,
            Arc::clone(&observer2) as Arc<dyn RewriteObserver>,
            spill.path(),
            64 * 1024 * 1024,
        );
        let plan2 = CompactionPlan::new(
            FileGroup::new(vec![vortex_scan_task(
                out1[0].file_path().to_owned(),
                out1[0].file_size_in_bytes(),
                Arc::new(schema),
                None,
                None,
                Some(9_000),
                Some(99),
            )]),
            "main",
            1,
        );
        let out2 = rewrite_vortex_plan(VortexRewriteParams {
            plan: &plan2,
            table: &table,
            policy: &policy,
            tenant,
            attempt_id: attempt2,
            context: &ctx2,
            time_column: "ts",
            bloom_columns: &[],
            shared_onpair_parsers: None,
        })
        .await
        .expect("second v3 rewrite");
        assert_eq!(out2.len(), 1);
        let batches2 = read_vortex_batches(out2[0].file_path(), tenant).await;
        assert_eq!(
            read_lineage(&batches2),
            expected,
            "second compaction must preserve exact materialized v3 lineage"
        );
    }

    /// Repeated file rolling from wide batches and mid-rewrite
    /// cancellation under output backpressure must never deadlock.
    #[tokio::test]
    async fn vortex_rewrite_wide_batch_rolling_and_cancellation_do_not_deadlock() {
        #[derive(Debug)]
        struct CancelOnFirstOpen(CancellationToken);
        impl RewriteObserver for CancelOnFirstOpen {
            fn on_event(&self, event: RewriteEvent) {
                if matches!(event, RewriteEvent::OutputOpened { .. }) {
                    self.0.cancel();
                }
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let spill = tempfile::tempdir().expect("spill");
        let tenant = test_tenant();

        let schema = IcebergSchema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                Arc::new(NestedField::required(
                    1,
                    "ts",
                    Type::Primitive(PrimitiveType::Timestamp),
                )),
                Arc::new(NestedField::required(
                    2,
                    "payload",
                    Type::Primitive(PrimitiveType::String),
                )),
            ])
            .build()
            .expect("schema");
        let arrow_schema =
            Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

        // Wide batch: 10_240 rows * 256-byte incompressible payload = ~2.6 MiB -> with target
        // 16 KiB, genuinely rolls > 8 Vortex files inside a single sorted batch (far exceeding
        // channel cap 2 + 4).
        let rows = 10_240_usize;
        let rows_i64 = i64::try_from(rows).expect("rows fits i64");
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let payloads: Vec<String> = (0..rows)
            .map(|_| {
                let mut s = String::with_capacity(256);
                for _ in 0..16 {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    let _ = std::fmt::Write::write_fmt(&mut s, format_args!("{state:016x}"));
                }
                s
            })
            .collect();
        let payload_refs: Vec<&str> = payloads.iter().map(String::as_str).collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![
                Arc::new(TimestampMicrosecondArray::from(
                    (0..rows_i64)
                        .map(|i| 1_700_000_000_000_000 + i)
                        .collect::<Vec<_>>(),
                )),
                Arc::new(StringArray::from(payload_refs)),
            ],
        )
        .expect("wide batch");
        let p = dir.path().join("wide.vortex");
        let u = p.to_string_lossy().into_owned();
        let len = write_vortex_fixture(&p, &batch, tenant, &u);

        let metadata = TableMetadataBuilder::new(
            schema.clone(),
            UnboundPartitionSpec::builder().build(),
            SortOrder::unsorted_order(),
            dir.path().to_string_lossy().into_owned(),
            FormatVersion::V2,
            HashMap::new(),
        )
        .expect("builder")
        .build()
        .expect("metadata")
        .metadata;

        let table = Table::builder()
            .file_io(local_file_io())
            .metadata(metadata)
            .identifier(TableIdent::from_strs(["ns", "wide"]).expect("ident"))
            .readonly(true)
            .runtime(iceberg::Runtime::current())
            .disable_cache()
            .build()
            .expect("table");

        let plan = CompactionPlan::new(
            FileGroup::new(vec![vortex_scan_task(
                u,
                len,
                Arc::new(schema),
                None,
                None,
                None,
                None,
            )]),
            "main",
            1,
        );
        let policy = test_policy(&table, 16 * 1024);

        // 1. Normal completion under timeout.
        let attempt1 = Uuid::now_v7();
        let observer1 = Arc::new(ForgeRewriteObserver::new());
        let cancel1 = CancellationToken::new();
        let (ctx1, forge1) = test_managed_context(
            attempt1,
            &cancel1,
            Arc::clone(&observer1) as Arc<dyn RewriteObserver>,
            spill.path(),
            128 * 1024 * 1024,
        );
        let out = tokio::time::timeout(
            Duration::from_secs(15),
            rewrite_vortex_plan(VortexRewriteParams {
                plan: &plan,
                table: &table,
                policy: &policy,
                tenant,
                attempt_id: attempt1,
                context: &ctx1,
                time_column: "ts",
                bloom_columns: &[],
                shared_onpair_parsers: None,
            }),
        )
        .await
        .expect("wide batch rolling must not deadlock")
        .expect("wide batch rolling succeeds");
        assert!(
            out.len() >= 5,
            "expected repeated rolling, got {} files",
            out.len()
        );
        let total_rows: u64 = out.iter().map(DataFile::record_count).sum();
        assert_eq!(total_rows, rows as u64);
        assert_eq!(forge1.scratch().used(), 0);

        // 2. Cancellation triggered on first OutputOpened under output backpressure.
        let attempt2 = Uuid::now_v7();
        let cancel2 = CancellationToken::new();
        let (ctx2, forge2) = test_managed_context(
            attempt2,
            &cancel2,
            Arc::new(CancelOnFirstOpen(cancel2.clone())),
            spill.path(),
            128 * 1024 * 1024,
        );
        let cancelled = tokio::time::timeout(
            Duration::from_secs(10),
            rewrite_vortex_plan(VortexRewriteParams {
                plan: &plan,
                table: &table,
                policy: &policy,
                tenant,
                attempt_id: attempt2,
                context: &ctx2,
                time_column: "ts",
                bloom_columns: &[],
                shared_onpair_parsers: None,
            }),
        )
        .await
        .expect("cancellation under output backpressure must not deadlock");
        assert!(matches!(cancelled, Err(ForgeError::Shutdown)));
        assert_eq!(forge2.scratch().used(), 0);
    }

    /// Sibling plans in one attempt must allocate distinct
    /// attempt-wide `logical_ordinal`s so observer evidence retains every
    /// plan's outputs when publication fails.
    #[tokio::test]
    async fn vortex_rewrite_sibling_plans_keep_distinct_attempt_wide_ordinals() {
        let dir = tempfile::tempdir().expect("tempdir");
        let spill = tempfile::tempdir().expect("spill");
        let tenant = test_tenant();
        let attempt_id = Uuid::now_v7();

        let schema = IcebergSchema::builder()
            .with_schema_id(0)
            .with_fields(vec![Arc::new(NestedField::required(
                1,
                "ts",
                Type::Primitive(PrimitiveType::Timestamp),
            ))])
            .build()
            .expect("schema");
        let arrow_schema =
            Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

        let b1 = RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![Arc::new(TimestampMicrosecondArray::from(vec![1000]))],
        )
        .expect("b1");
        let b2 = RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![Arc::new(TimestampMicrosecondArray::from(vec![2000]))],
        )
        .expect("b2");
        let p1 = dir.path().join("p1.vortex");
        let p2 = dir.path().join("p2.vortex");
        let u1 = p1.to_string_lossy().into_owned();
        let u2 = p2.to_string_lossy().into_owned();
        let l1 = write_vortex_fixture(&p1, &b1, tenant, &u1);
        let l2 = write_vortex_fixture(&p2, &b2, tenant, &u2);

        let metadata = TableMetadataBuilder::new(
            schema.clone(),
            UnboundPartitionSpec::builder().build(),
            SortOrder::unsorted_order(),
            dir.path().to_string_lossy().into_owned(),
            FormatVersion::V2,
            HashMap::new(),
        )
        .expect("builder")
        .build()
        .expect("metadata")
        .metadata;

        let table = Table::builder()
            .file_io(local_file_io())
            .metadata(metadata)
            .identifier(TableIdent::from_strs(["ns", "siblings"]).expect("ident"))
            .readonly(true)
            .runtime(iceberg::Runtime::current())
            .disable_cache()
            .build()
            .expect("table");

        let policy = test_policy(&table, 64 * 1024 * 1024);
        let observer = Arc::new(ForgeRewriteObserver::new());
        let cancel = CancellationToken::new();
        let (context, _forge) = test_managed_context(
            attempt_id,
            &cancel,
            Arc::clone(&observer) as Arc<dyn RewriteObserver>,
            spill.path(),
            64 * 1024 * 1024,
        );

        let plan_a = CompactionPlan::new(
            FileGroup::new(vec![vortex_scan_task(
                u1,
                l1,
                Arc::new(schema.clone()),
                None,
                None,
                None,
                None,
            )]),
            "main",
            1,
        );
        let plan_b = CompactionPlan::new(
            FileGroup::new(vec![vortex_scan_task(
                u2,
                l2,
                Arc::new(schema),
                None,
                None,
                None,
                None,
            )]),
            "main",
            1,
        );

        let out_a = rewrite_vortex_plan(VortexRewriteParams {
            plan: &plan_a,
            table: &table,
            policy: &policy,
            tenant,
            attempt_id,
            context: &context,
            time_column: "ts",
            bloom_columns: &[],
            shared_onpair_parsers: None,
        })
        .await
        .expect("plan A");
        let out_b = rewrite_vortex_plan(VortexRewriteParams {
            plan: &plan_b,
            table: &table,
            policy: &policy,
            tenant,
            attempt_id,
            context: &context,
            time_column: "ts",
            bloom_columns: &[],
            shared_onpair_parsers: None,
        })
        .await
        .expect("plan B");

        let recorded: Vec<OutputIdentity> = observer.outputs();
        assert_eq!(
            recorded.len(),
            2,
            "both sibling plan outputs must remain in observer"
        );
        assert_ne!(
            recorded[0].logical_ordinal, recorded[1].logical_ordinal,
            "sibling plans must have distinct attempt-wide logical ordinals"
        );
        let paths: Vec<&str> = recorded.iter().map(|o| o.path.as_str()).collect();
        assert_eq!(paths, vec![out_a[0].file_path(), out_b[0].file_path()]);
    }

    /// Temporary Vortex outputs must charge the process scratch
    /// ledger and clean up all files and charges on write, upload, and
    /// cancellation failures.
    #[tokio::test]
    async fn vortex_rewrite_charges_scratch_and_cleans_up_on_write_and_upload_failures() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tenant = test_tenant();

        let schema = IcebergSchema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                Arc::new(NestedField::required(
                    1,
                    "ts",
                    Type::Primitive(PrimitiveType::Timestamp),
                )),
                Arc::new(NestedField::required(
                    2,
                    "payload",
                    Type::Primitive(PrimitiveType::String),
                )),
            ])
            .build()
            .expect("schema");
        let arrow_schema =
            Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

        let payload = "y".repeat(512);
        let batch = RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![
                Arc::new(TimestampMicrosecondArray::from(vec![1000; 256])),
                Arc::new(StringArray::from(vec![payload.as_str(); 256])),
            ],
        )
        .expect("batch");
        let p = dir.path().join("in.vortex");
        let u = p.to_string_lossy().into_owned();
        let len = write_vortex_fixture(&p, &batch, tenant, &u);

        let metadata = TableMetadataBuilder::new(
            schema.clone(),
            UnboundPartitionSpec::builder().build(),
            SortOrder::unsorted_order(),
            dir.path().to_string_lossy().into_owned(),
            FormatVersion::V2,
            HashMap::new(),
        )
        .expect("builder")
        .build()
        .expect("metadata")
        .metadata;

        let table = Table::builder()
            .file_io(local_file_io())
            .metadata(metadata)
            .identifier(TableIdent::from_strs(["ns", "scratch"]).expect("ident"))
            .readonly(true)
            .runtime(iceberg::Runtime::current())
            .disable_cache()
            .build()
            .expect("table");

        let plan = CompactionPlan::new(
            FileGroup::new(vec![vortex_scan_task(
                u,
                len,
                Arc::new(schema),
                None,
                None,
                None,
                None,
            )]),
            "main",
            1,
        );
        let policy = test_policy(&table, 64 * 1024 * 1024);

        // 1. Scratch budget too small (128 bytes): must fail write AND leave 0 bytes / 0 files.
        let spill1 = tempfile::tempdir().expect("spill1");
        let attempt1 = Uuid::now_v7();
        let observer1 = Arc::new(ForgeRewriteObserver::new());
        let cancel1 = CancellationToken::new();
        let (ctx1, forge1) = test_managed_context(
            attempt1,
            &cancel1,
            Arc::clone(&observer1) as Arc<dyn RewriteObserver>,
            spill1.path(),
            128,
        );
        let write_err = rewrite_vortex_plan(VortexRewriteParams {
            plan: &plan,
            table: &table,
            policy: &policy,
            tenant,
            attempt_id: attempt1,
            context: &ctx1,
            time_column: "ts",
            bloom_columns: &[],
            shared_onpair_parsers: None,
        })
        .await;
        assert!(
            write_err.is_err(),
            "writing a Vortex output larger than the scratch budget must fail"
        );
        drop(ctx1);
        assert_eq!(
            forge1.scratch().used(),
            0,
            "scratch ledger must return to 0 after write failure"
        );
        assert_eq!(
            std::fs::read_dir(spill1.path())
                .expect("read spill1")
                .count(),
            0,
            "no leftover temp files after write failure"
        );

        // 2. Upload failure (data_location points to a non-existent scheme / invalid path).
        let spill2 = tempfile::tempdir().expect("spill2");
        let attempt2 = Uuid::now_v7();
        let observer2 = Arc::new(ForgeRewriteObserver::new());
        let cancel2 = CancellationToken::new();
        let (ctx2, forge2) = test_managed_context(
            attempt2,
            &cancel2,
            Arc::clone(&observer2) as Arc<dyn RewriteObserver>,
            spill2.path(),
            64 * 1024 * 1024,
        );
        // Make the destination directory a regular file so local fs upload fails.
        let blocking_file = dir.path().join("data").join("forge");
        std::fs::create_dir_all(blocking_file.parent().expect("parent")).expect("mkdir");
        std::fs::write(&blocking_file, b"not-a-directory").expect("block dir");
        let upload_err = rewrite_vortex_plan(VortexRewriteParams {
            plan: &plan,
            table: &table,
            policy: &policy,
            tenant,
            attempt_id: attempt2,
            context: &ctx2,
            time_column: "ts",
            bloom_columns: &[],
            shared_onpair_parsers: None,
        })
        .await;
        assert!(
            upload_err.is_err(),
            "upload to blocked destination must fail"
        );
        drop(ctx2);
        assert_eq!(
            forge2.scratch().used(),
            0,
            "scratch ledger must return to 0 after upload failure"
        );
        assert_eq!(
            std::fs::read_dir(spill2.path())
                .expect("read spill2")
                .count(),
            0,
            "no leftover temp files after upload failure"
        );
    }

    /// String partition values containing reserved characters
    /// (`?`, `#`, `//`, `..`) must be escaped through Iceberg's
    /// `PartitionSpec::partition_to_path` and pass `ForgeOutputIdentity::validate`.
    #[tokio::test]
    async fn vortex_rewrite_escapes_reserved_partition_characters_and_validates_identity() {
        let dir = tempfile::tempdir().expect("tempdir");
        let spill = tempfile::tempdir().expect("spill");
        let tenant = test_tenant();
        let attempt_id = Uuid::now_v7();

        let schema = IcebergSchema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                Arc::new(NestedField::required(
                    1,
                    "ts",
                    Type::Primitive(PrimitiveType::Timestamp),
                )),
                Arc::new(NestedField::required(
                    2,
                    "region",
                    Type::Primitive(PrimitiveType::String),
                )),
            ])
            .build()
            .expect("schema");
        let arrow_schema =
            Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

        let reserved_values = vec!["us?east#1", "a//b", "a/../b"];
        let batch = RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![
                Arc::new(TimestampMicrosecondArray::from(vec![1000, 2000, 3000])),
                Arc::new(StringArray::from(reserved_values.clone())),
            ],
        )
        .expect("batch");
        let p = dir.path().join("reserved.vortex");
        let u = p.to_string_lossy().into_owned();
        let len = write_vortex_fixture(&p, &batch, tenant, &u);

        let spec = UnboundPartitionSpec::builder()
            .with_spec_id(0)
            .add_partition_field(2, "region", Transform::Identity)
            .expect("region field")
            .build();

        let metadata = TableMetadataBuilder::new(
            schema.clone(),
            spec,
            SortOrder::unsorted_order(),
            dir.path().to_string_lossy().into_owned(),
            FormatVersion::V2,
            HashMap::new(),
        )
        .expect("builder")
        .build()
        .expect("metadata")
        .metadata;

        let table = Table::builder()
            .file_io(local_file_io())
            .metadata(metadata)
            .identifier(TableIdent::from_strs(["ns", "reserved"]).expect("ident"))
            .readonly(true)
            .runtime(iceberg::Runtime::current())
            .disable_cache()
            .build()
            .expect("table");

        let plan = CompactionPlan::new(
            FileGroup::new(vec![vortex_scan_task(
                u,
                len,
                Arc::new(schema),
                Some(Struct::from_iter([Some(Literal::Primitive(
                    PrimitiveLiteral::String("a/../b".to_owned()),
                ))])),
                None,
                None,
                None,
            )]),
            "main",
            1,
        );
        let policy = test_policy(&table, 64 * 1024 * 1024);
        let observer = Arc::new(ForgeRewriteObserver::new());
        let cancel = CancellationToken::new();
        let (context, _forge) = test_managed_context(
            attempt_id,
            &cancel,
            Arc::clone(&observer) as Arc<dyn RewriteObserver>,
            spill.path(),
            64 * 1024 * 1024,
        );

        let outputs = rewrite_vortex_plan(VortexRewriteParams {
            plan: &plan,
            table: &table,
            policy: &policy,
            tenant,
            attempt_id,
            context: &context,
            time_column: "ts",
            bloom_columns: &[],
            shared_onpair_parsers: None,
        })
        .await
        .expect("reserved partition strings must compact cleanly");

        assert_eq!(
            outputs.len(),
            3,
            "each distinct reserved partition value gets an output"
        );
        let forge_root = crate::catalog::layout::forge_data_root(table.metadata().location());
        let mut seen_values = Vec::new();
        for df in &outputs {
            ForgeOutputIdentity::validate(
                df.file_path(),
                &forge_root,
                attempt_id,
                policy.table_version,
            )
            .expect("output path must be canonical and pass ForgeOutputIdentity::validate");
            assert!(!df.file_path().contains('?'));
            assert!(!df.file_path().contains('#'));
            if let Some(Some(Literal::Primitive(PrimitiveLiteral::String(val)))) =
                df.partition().fields().first()
            {
                seen_values.push(val.clone());
            }
        }
        seen_values.sort();
        let mut expected_values: Vec<String> =
            reserved_values.into_iter().map(str::to_owned).collect();
        expected_values.sort();
        assert_eq!(seen_values, expected_values);
    }

    /// High-cardinality partition fanout exceeding `MAX_OPEN_PARTITION_WRITERS`
    /// must cap simultaneously open partition writers while preserving every
    /// partition and row accurately across sealed outputs.
    #[tokio::test]
    async fn vortex_rewrite_caps_open_partition_writers_under_high_cardinality_fanout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let spill = tempfile::tempdir().expect("spill");
        let tenant = test_tenant();
        let attempt_id = Uuid::now_v7();
        let partition_count = MAX_OPEN_PARTITION_WRITERS * 2;

        let arrow_schema = Arc::new(Schema::new(vec![
            Field::new(
                "ts",
                DataType::Timestamp(TimeUnit::Microsecond, None),
                false,
            )
            .with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                "1".to_owned(),
            )])),
            Field::new("part_key", DataType::Utf8, false).with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                "2".to_owned(),
            )])),
            Field::new("seq", DataType::Int64, false).with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                "3".to_owned(),
            )])),
        ]));

        // Two rows per partition, interleaved across all 32 partitions so every
        // partition is visited twice and triggers eviction under the cap.
        let total_rows = partition_count * 2;
        let ts_vals: Vec<i64> = (0..total_rows)
            .map(|i| 1_000 + i64::try_from(i).expect("row index fits i64"))
            .collect();
        let part_vals: Vec<String> = (0..total_rows)
            .map(|i| format!("p{:02}", i % partition_count))
            .collect();
        let seq_vals: Vec<i64> = (0..total_rows)
            .map(|i| i64::try_from(i).expect("row index fits i64"))
            .collect();
        let part_refs: Vec<&str> = part_vals.iter().map(String::as_str).collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![
                Arc::new(TimestampMicrosecondArray::from(ts_vals)),
                Arc::new(StringArray::from(part_refs)),
                Arc::new(Int64Array::from(seq_vals)),
            ],
        )
        .expect("batch");

        let input_path = dir.path().join("high_cardinality.vortex");
        let u = input_path.to_string_lossy().into_owned();
        let len = write_vortex_fixture(&input_path, &batch, tenant, &u);

        let schema = iceberg::spec::Schema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                NestedField::required(1, "ts", Type::Primitive(PrimitiveType::Timestamp)).into(),
                NestedField::required(2, "part_key", Type::Primitive(PrimitiveType::String)).into(),
                NestedField::required(3, "seq", Type::Primitive(PrimitiveType::Long)).into(),
            ])
            .build()
            .expect("schema");
        let spec = UnboundPartitionSpec::builder()
            .with_spec_id(0)
            .add_partition_field(2, "part_key", Transform::Identity)
            .expect("field")
            .build();
        let sort_order = SortOrder::builder()
            .with_order_id(1)
            .with_sort_field(SortField {
                source_id: 1,
                transform: Transform::Identity,
                direction: SortDirection::Ascending,
                null_order: NullOrder::First,
            })
            .build(&schema)
            .expect("sort order");
        let metadata = TableMetadataBuilder::new(
            schema.clone(),
            spec,
            sort_order,
            dir.path().to_string_lossy().into_owned(),
            FormatVersion::V2,
            HashMap::new(),
        )
        .expect("meta builder")
        .build()
        .expect("meta")
        .metadata;
        let table = Table::builder()
            .file_io(local_file_io())
            .metadata(metadata)
            .identifier(TableIdent::from_strs(["ns", "high_card"]).expect("ident"))
            .readonly(true)
            .runtime(iceberg::Runtime::current())
            .disable_cache()
            .build()
            .expect("table");

        let plan = CompactionPlan::new(
            FileGroup::new(vec![vortex_scan_task(
                u,
                len,
                Arc::new(schema),
                Some(Struct::from_iter([Some(Literal::Primitive(
                    PrimitiveLiteral::String("p00".to_owned()),
                ))])),
                None,
                None,
                None,
            )]),
            "main",
            1,
        );
        let policy = test_policy(&table, 64 * 1024 * 1024);
        let observer = Arc::new(ForgeRewriteObserver::new());
        let cancel = CancellationToken::new();
        let (context, _forge) = test_managed_context(
            attempt_id,
            &cancel,
            Arc::clone(&observer) as Arc<dyn RewriteObserver>,
            spill.path(),
            64 * 1024 * 1024,
        );

        let metrics = Arc::new(VortexRewriteTestMetrics::default());
        let outputs = rewrite_vortex_plan_inner(
            VortexRewriteParams {
                plan: &plan,
                table: &table,
                policy: &policy,
                tenant,
                attempt_id,
                context: &context,
                time_column: "ts",
                bloom_columns: &[],
                shared_onpair_parsers: None,
            },
            Some(Arc::clone(&metrics)),
        )
        .await
        .expect("high-cardinality partition fanout must succeed");

        let peak = metrics.peak_open_writers.load(Ordering::SeqCst);
        assert!(
            peak <= MAX_OPEN_PARTITION_WRITERS,
            "active open partition writers ({peak}) must never exceed MAX_OPEN_PARTITION_WRITERS ({MAX_OPEN_PARTITION_WRITERS})"
        );
        assert!(
            peak == MAX_OPEN_PARTITION_WRITERS,
            "32 distinct partitions should saturate MAX_OPEN_PARTITION_WRITERS ({MAX_OPEN_PARTITION_WRITERS}), observed {peak}"
        );
        assert!(
            outputs.len() >= partition_count,
            "expected at least {partition_count} output files, got {}",
            outputs.len()
        );

        let mut observed_rows: Vec<(String, i64)> = Vec::new();
        for df in &outputs {
            let batches = read_vortex_batches(df.file_path(), tenant).await;
            for b in batches {
                let parts = b
                    .column_by_name("part_key")
                    .expect("part_key")
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .expect("part_key string");
                let seqs = b
                    .column_by_name("seq")
                    .expect("seq")
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("seq int64");
                for row in 0..b.num_rows() {
                    observed_rows.push((parts.value(row).to_owned(), seqs.value(row)));
                }
            }
        }
        observed_rows.sort();
        let mut expected_rows: Vec<(String, i64)> = (0..total_rows)
            .map(|i| {
                (
                    format!("p{:02}", i % partition_count),
                    i64::try_from(i).expect("row index fits i64"),
                )
            })
            .collect();
        expected_rows.sort();
        assert_eq!(observed_rows, expected_rows);
    }

    /// Multi-file parallel scan, parallel sort, and parallel Vortex writer
    /// pipelines must preserve every row and v3 row-lineage tuple, sort each
    /// output file by the Iceberg sort order, emit distinct attempt-wide
    /// ordinals, respect `MAX_OPEN_PARTITION_WRITERS`, and leave zero scratch
    /// bytes behind.
    #[tokio::test]
    async fn vortex_rewrite_parallel_scan_sort_and_writers_preserve_rows_and_sort_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let spill = tempfile::tempdir().expect("spill");
        let tenant = test_tenant();
        let attempt_id = Uuid::now_v7();

        let schema = IcebergSchema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                Arc::new(NestedField::required(
                    1,
                    "ts",
                    Type::Primitive(PrimitiveType::Timestamp),
                )),
                Arc::new(NestedField::required(
                    2,
                    "payload",
                    Type::Primitive(PrimitiveType::String),
                )),
            ])
            .build()
            .expect("schema");
        let arrow_schema =
            Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

        let file_count = 8_usize;
        let rows_per_file = 512_usize;
        let mut state = 0xD1B5_4A32_D192_ED03_u64;
        let mut tasks = Vec::with_capacity(file_count);
        let mut expected: Vec<(i64, i64, i64)> = Vec::with_capacity(file_count * rows_per_file);

        for file_idx in 0..file_count {
            let first_row_id = i64::try_from(file_idx * rows_per_file).expect("fits i64");
            let data_seq = i64::try_from(file_idx + 1).expect("fits i64");
            let mut ts_vals = Vec::with_capacity(rows_per_file);
            let mut payloads = Vec::with_capacity(rows_per_file);
            for row_idx in 0..rows_per_file {
                // Reverse timestamp order inside every file so SortExec must sort.
                let ts = 1_700_000_000_000_000
                    + i64::try_from((rows_per_file - row_idx) * file_count + file_idx)
                        .expect("fits i64");
                ts_vals.push(ts);
                let mut s = String::with_capacity(128);
                for _ in 0..8 {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    let _ = std::fmt::Write::write_fmt(&mut s, format_args!("{state:016x}"));
                }
                payloads.push(s);
                expected.push((
                    ts,
                    first_row_id + i64::try_from(row_idx).expect("fits i64"),
                    data_seq,
                ));
            }
            let payload_refs: Vec<&str> = payloads.iter().map(String::as_str).collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&arrow_schema),
                vec![
                    Arc::new(TimestampMicrosecondArray::from(ts_vals)),
                    Arc::new(StringArray::from(payload_refs)),
                ],
            )
            .expect("batch");
            let path = dir.path().join(format!("in_{file_idx:02}.vortex"));
            let uri = path.to_string_lossy().into_owned();
            let len = write_vortex_fixture(&path, &batch, tenant, &uri);
            tasks.push(vortex_scan_task(
                uri,
                len,
                Arc::new(schema.clone()),
                None,
                None,
                Some(first_row_id),
                Some(data_seq),
            ));
        }

        let sort_order = SortOrder::builder()
            .with_order_id(1)
            .with_sort_field(SortField {
                source_id: 1,
                transform: Transform::Identity,
                direction: SortDirection::Ascending,
                null_order: NullOrder::First,
            })
            .build(&schema)
            .expect("sort order");
        let metadata = TableMetadataBuilder::new(
            schema.clone(),
            UnboundPartitionSpec::builder().build(),
            sort_order,
            dir.path().to_string_lossy().into_owned(),
            FormatVersion::V3,
            HashMap::new(),
        )
        .expect("builder")
        .build()
        .expect("metadata")
        .metadata;
        let table = Table::builder()
            .file_io(local_file_io())
            .metadata(metadata)
            .identifier(TableIdent::from_strs(["ns", "parallel_vortex"]).expect("ident"))
            .readonly(true)
            .runtime(iceberg::Runtime::current())
            .disable_cache()
            .build()
            .expect("table");

        let mut plan = CompactionPlan::new(FileGroup::new(tasks), "main", 1);
        plan.file_group.executor_parallelism = 4;
        // Target 64 KiB so total input (~512 KiB+) activates all 4 admitted parallel writers.
        let policy = test_policy(&table, 64 * 1024);
        let observer = Arc::new(ForgeRewriteObserver::new());
        let cancel = CancellationToken::new();
        let (context, forge) = test_managed_context(
            attempt_id,
            &cancel,
            Arc::clone(&observer) as Arc<dyn RewriteObserver>,
            spill.path(),
            128 * 1024 * 1024,
        );

        let metrics = Arc::new(VortexRewriteTestMetrics::default());
        let outputs = rewrite_vortex_plan_inner(
            VortexRewriteParams {
                plan: &plan,
                table: &table,
                policy: &policy,
                tenant,
                attempt_id,
                context: &context,
                time_column: "ts",
                bloom_columns: &[],
                shared_onpair_parsers: None,
            },
            Some(Arc::clone(&metrics)),
        )
        .await
        .expect("parallel rewrite must succeed");

        assert_eq!(metrics.scan_partitions.load(Ordering::SeqCst), 4);
        assert_eq!(metrics.writer_workers.load(Ordering::SeqCst), 4);
        assert!(
            outputs.len() >= 4,
            "expected at least 4 parallel outputs, got {}",
            outputs.len()
        );
        let peak = metrics.peak_open_writers.load(Ordering::SeqCst);
        assert!(
            peak <= MAX_OPEN_PARTITION_WRITERS,
            "peak open writers ({peak}) must never exceed {MAX_OPEN_PARTITION_WRITERS}"
        );
        assert_eq!(metrics.active_open_writers.load(Ordering::SeqCst), 0);
        assert_eq!(forge.scratch().used(), 0);

        let forge_root = crate::catalog::layout::forge_data_root(table.metadata().location());
        let mut writer_keys = std::collections::HashSet::new();
        let mut observed: Vec<(i64, i64, i64)> = Vec::new();
        for df in &outputs {
            let id = ForgeOutputIdentity::validate(
                df.file_path(),
                &forge_root,
                attempt_id,
                policy.table_version,
            )
            .expect("valid identity");
            assert!(writer_keys.insert(id.writer_key()), "unique writer key");

            let batches = read_vortex_batches(df.file_path(), tenant).await;
            let mut prev_ts = i64::MIN;
            for b in batches {
                let ts_col = b
                    .column_by_name("ts")
                    .expect("ts")
                    .as_any()
                    .downcast_ref::<TimestampMicrosecondArray>()
                    .expect("ts array");
                let row_id_col = b
                    .column_by_name(RESERVED_COL_NAME_ROW_ID)
                    .expect("_row_id")
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("_row_id array");
                let seq_col = b
                    .column_by_name(RESERVED_COL_NAME_LAST_UPDATED_SEQUENCE_NUMBER)
                    .expect("_last_updated_sequence_number")
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("seq array");
                for row in 0..b.num_rows() {
                    let ts = ts_col.value(row);
                    assert!(ts >= prev_ts, "each output file must be sorted by ts");
                    prev_ts = ts;
                    observed.push((ts, row_id_col.value(row), seq_col.value(row)));
                }
            }
        }
        observed.sort_unstable();
        expected.sort_unstable();
        assert_eq!(observed, expected);
    }

    /// Scan and writer fanout must strictly obey the plan's admitted
    /// `recommended_executor_parallelism` rather than host CPU count: a
    /// multi-file plan admitted at parallelism 1 runs 1 scan partition and 1
    /// writer worker, while the same plan admitted at parallelism 3 runs 3
    /// scan partitions and 3 writer workers deterministically.
    ///
    /// # Panics
    ///
    /// Panics if fixture construction fails or scan/writer fanout deviates from
    /// the plan's admitted parallelism.
    #[tokio::test]
    async fn vortex_rewrite_strictly_bounds_scan_and_writer_fanout_by_admitted_parallelism() {
        let dir = tempfile::tempdir().expect("tempdir");
        let spill = tempfile::tempdir().expect("spill");
        let tenant = test_tenant();

        let schema = IcebergSchema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                Arc::new(NestedField::required(
                    1,
                    "ts",
                    Type::Primitive(PrimitiveType::Timestamp),
                )),
                Arc::new(NestedField::required(
                    2,
                    "payload",
                    Type::Primitive(PrimitiveType::String),
                )),
            ])
            .build()
            .expect("schema");
        let arrow_schema =
            Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

        let file_count = 6_usize;
        let rows_per_file = 400_usize;
        let mut state = 0x51A7_E9F1_C3B2_04D5_u64;
        let mut tasks = Vec::with_capacity(file_count);
        for file_idx in 0..file_count {
            let mut ts_vals = Vec::with_capacity(rows_per_file);
            let mut payloads = Vec::with_capacity(rows_per_file);
            for row_idx in 0..rows_per_file {
                ts_vals.push(
                    1_700_000_000_000_000
                        + i64::try_from((rows_per_file - row_idx) * file_count + file_idx)
                            .expect("fits i64"),
                );
                let mut s = String::with_capacity(128);
                for _ in 0..8 {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    let _ = std::fmt::Write::write_fmt(&mut s, format_args!("{state:016x}"));
                }
                payloads.push(s);
            }
            let payload_refs: Vec<&str> = payloads.iter().map(String::as_str).collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&arrow_schema),
                vec![
                    Arc::new(TimestampMicrosecondArray::from(ts_vals)),
                    Arc::new(StringArray::from(payload_refs)),
                ],
            )
            .expect("batch");
            let path = dir.path().join(format!("admitted_{file_idx:02}.vortex"));
            let uri = path.to_string_lossy().into_owned();
            let len = write_vortex_fixture(&path, &batch, tenant, &uri);
            tasks.push(vortex_scan_task(
                uri,
                len,
                Arc::new(schema.clone()),
                None,
                None,
                None,
                Some(1),
            ));
        }

        let sort_order = SortOrder::builder()
            .with_order_id(1)
            .with_sort_field(SortField {
                source_id: 1,
                transform: Transform::Identity,
                direction: SortDirection::Ascending,
                null_order: NullOrder::First,
            })
            .build(&schema)
            .expect("sort order");
        let metadata = TableMetadataBuilder::new(
            schema.clone(),
            UnboundPartitionSpec::builder().build(),
            sort_order,
            dir.path().to_string_lossy().into_owned(),
            FormatVersion::V2,
            HashMap::new(),
        )
        .expect("builder")
        .build()
        .expect("metadata")
        .metadata;
        let table = Table::builder()
            .file_io(local_file_io())
            .metadata(metadata)
            .identifier(TableIdent::from_strs(["ns", "admitted_par"]).expect("ident"))
            .readonly(true)
            .runtime(iceberg::Runtime::current())
            .disable_cache()
            .build()
            .expect("table");
        // Small target so expected_outputs >= 3 whenever admitted_parallelism allows it.
        let policy = test_policy(&table, 64 * 1024);

        // Case 1: admitted parallelism = 1 must strictly bound both scan and writer fanout to 1.
        let mut plan_one = CompactionPlan::new(FileGroup::new(tasks.clone()), "main", 1);
        plan_one.file_group.executor_parallelism = 1;
        let attempt_one = Uuid::now_v7();
        let observer_one = Arc::new(ForgeRewriteObserver::new());
        let cancel_one = CancellationToken::new();
        let (ctx_one, _forge_one) = test_managed_context(
            attempt_one,
            &cancel_one,
            Arc::clone(&observer_one) as Arc<dyn RewriteObserver>,
            spill.path(),
            128 * 1024 * 1024,
        );
        let metrics_one = Arc::new(VortexRewriteTestMetrics::default());
        let outputs_one = rewrite_vortex_plan_inner(
            VortexRewriteParams {
                plan: &plan_one,
                table: &table,
                policy: &policy,
                tenant,
                attempt_id: attempt_one,
                context: &ctx_one,
                time_column: "ts",
                bloom_columns: &[],
                shared_onpair_parsers: None,
            },
            Some(Arc::clone(&metrics_one)),
        )
        .await
        .expect("parallelism=1 rewrite must succeed");
        assert_eq!(metrics_one.scan_partitions.load(Ordering::SeqCst), 1);
        assert_eq!(metrics_one.writer_workers.load(Ordering::SeqCst), 1);
        assert_eq!(metrics_one.active_open_writers.load(Ordering::SeqCst), 0);
        assert!(!outputs_one.is_empty());

        // Case 2: admitted parallelism = 3 must deterministically run 3 scan partitions and 3 writers.
        let mut plan_three = CompactionPlan::new(FileGroup::new(tasks), "main", 1);
        plan_three.file_group.executor_parallelism = 3;
        let attempt_three = Uuid::now_v7();
        let observer_three = Arc::new(ForgeRewriteObserver::new());
        let cancel_three = CancellationToken::new();
        let (ctx_three, _forge_three) = test_managed_context(
            attempt_three,
            &cancel_three,
            Arc::clone(&observer_three) as Arc<dyn RewriteObserver>,
            spill.path(),
            128 * 1024 * 1024,
        );
        let metrics_three = Arc::new(VortexRewriteTestMetrics::default());
        let outputs_three = rewrite_vortex_plan_inner(
            VortexRewriteParams {
                plan: &plan_three,
                table: &table,
                policy: &policy,
                tenant,
                attempt_id: attempt_three,
                context: &ctx_three,
                time_column: "ts",
                bloom_columns: &[],
                shared_onpair_parsers: None,
            },
            Some(Arc::clone(&metrics_three)),
        )
        .await
        .expect("parallelism=3 rewrite must succeed");
        assert_eq!(metrics_three.scan_partitions.load(Ordering::SeqCst), 3);
        assert_eq!(metrics_three.writer_workers.load(Ordering::SeqCst), 3);
        assert_eq!(metrics_three.active_open_writers.load(Ordering::SeqCst), 0);
        assert!(outputs_three.len() >= 3);
    }

    /// Shared instrumentation state for [`InstrumentedMultipartStorage`].
    #[derive(Debug)]
    struct MultipartProbeState {
        /// Total destination writers opened.
        opened: std::sync::atomic::AtomicUsize,
        /// Total destination writers cleanly closed via `FileWrite::close`.
        closed: std::sync::atomic::AtomicUsize,
        /// Destination writers where `close` was invoked (even if `close` failed).
        close_attempted: std::sync::atomic::AtomicUsize,
        /// Destination writers dropped without ever completing `close`.
        dropped_unclosed: std::sync::atomic::AtomicUsize,
        /// Optional writer ordinal (0-based) whose `close` returns an I/O error.
        fail_close_ordinal: Option<usize>,
        /// Optional writer ordinal (0-based) whose second `write` chunk returns an I/O error.
        fail_write_after_first_chunk_ordinal: Option<usize>,
        /// Notified each time a writer reaches its first `write` call.
        started_notify: tokio::sync::Notify,
        /// Gate released by the test after observing concurrent in-flight uploads.
        release_gate: tokio::sync::Notify,
        /// Whether `release_gate` has already been opened.
        released: std::sync::atomic::AtomicBool,
    }

    impl MultipartProbeState {
        /// Creates a new probe state with optional error injection on `fail_close_ordinal`.
        fn new(fail_close_ordinal: Option<usize>) -> Arc<Self> {
            Self::with_failures(fail_close_ordinal, None)
        }

        /// Creates a new probe state with optional error injection on close or
        /// after the first successful chunk write.
        fn with_failures(
            fail_close_ordinal: Option<usize>,
            fail_write_after_first_chunk_ordinal: Option<usize>,
        ) -> Arc<Self> {
            Arc::new(Self {
                opened: std::sync::atomic::AtomicUsize::new(0),
                closed: std::sync::atomic::AtomicUsize::new(0),
                close_attempted: std::sync::atomic::AtomicUsize::new(0),
                dropped_unclosed: std::sync::atomic::AtomicUsize::new(0),
                fail_close_ordinal,
                fail_write_after_first_chunk_ordinal,
                started_notify: tokio::sync::Notify::new(),
                release_gate: tokio::sync::Notify::new(),
                released: std::sync::atomic::AtomicBool::new(false),
            })
        }

        /// Opens the release gate so all paused writers can finish writing and closing.
        fn release(&self) {
            self.released.store(true, Ordering::SeqCst);
            self.release_gate.notify_waiters();
        }
    }

    /// Test-only [`iceberg::io::FileWrite`] wrapper that detects abandoned
    /// multipart writers dropped before `close` completes.
    struct InstrumentedFileWrite {
        /// Underlying local-filesystem writer.
        inner: Box<dyn iceberg::io::FileWrite>,
        /// Shared probe counters and synchronization gates.
        state: Arc<MultipartProbeState>,
        /// Zero-based writer ordinal assigned when opened.
        ordinal: usize,
        /// Number of `write` chunks successfully forwarded to `inner`.
        writes_completed: usize,
        /// Whether this writer already waited at the pause barrier.
        paused_once: bool,
        /// Whether `close` has already been invoked.
        closed: bool,
    }

    impl Drop for InstrumentedFileWrite {
        fn drop(&mut self) {
            if !self.closed {
                self.state.dropped_unclosed.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    #[async_trait::async_trait]
    impl iceberg::io::FileWrite for InstrumentedFileWrite {
        async fn write(&mut self, bs: bytes::Bytes) -> iceberg::Result<()> {
            if self.writes_completed >= 1
                && self.state.fail_write_after_first_chunk_ordinal == Some(self.ordinal)
            {
                return Err(iceberg::Error::new(
                    iceberg::ErrorKind::Unexpected,
                    "injected multipart chunk write failure",
                ));
            }
            self.inner.write(bs).await?;
            self.writes_completed += 1;
            if !self.paused_once {
                self.paused_once = true;
                self.state.started_notify.notify_waiters();
                while !self.state.released.load(Ordering::SeqCst) {
                    self.state.release_gate.notified().await;
                }
            }
            Ok(())
        }

        async fn close(&mut self) -> iceberg::Result<()> {
            self.closed = true;
            self.state.close_attempted.fetch_add(1, Ordering::SeqCst);
            if self.state.fail_close_ordinal == Some(self.ordinal) {
                return Err(iceberg::Error::new(
                    iceberg::ErrorKind::Unexpected,
                    "injected multipart close failure",
                ));
            }
            let res = self.inner.close().await;
            if res.is_ok() {
                self.state.closed.fetch_add(1, Ordering::SeqCst);
            }
            res
        }
    }

    /// Test-only [`iceberg::io::Storage`] delegating reads to local disk while
    /// wrapping every output writer in [`InstrumentedFileWrite`].
    #[derive(Debug, Clone)]
    struct InstrumentedMultipartStorage {
        /// Underlying local filesystem storage.
        inner: Arc<dyn iceberg::io::Storage>,
        /// Shared upload lifecycle probe state.
        state: Arc<MultipartProbeState>,
    }

    impl serde::Serialize for InstrumentedMultipartStorage {
        fn serialize<S: serde::Serializer>(&self, _s: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("test-only storage"))
        }
    }

    impl<'de> serde::Deserialize<'de> for InstrumentedMultipartStorage {
        fn deserialize<D: serde::Deserializer<'de>>(_d: D) -> Result<Self, D::Error> {
            Err(serde::de::Error::custom("test-only storage"))
        }
    }

    #[async_trait::async_trait]
    #[typetag::serde]
    impl iceberg::io::Storage for InstrumentedMultipartStorage {
        async fn exists(&self, path: &str) -> iceberg::Result<bool> {
            self.inner.exists(path).await
        }

        async fn metadata(&self, path: &str) -> iceberg::Result<iceberg::io::FileMetadata> {
            self.inner.metadata(path).await
        }

        async fn read(&self, path: &str) -> iceberg::Result<bytes::Bytes> {
            self.inner.read(path).await
        }

        async fn reader(&self, path: &str) -> iceberg::Result<Box<dyn FileRead>> {
            self.inner.reader(path).await
        }

        async fn write(&self, path: &str, bs: bytes::Bytes) -> iceberg::Result<()> {
            self.inner.write(path, bs).await
        }

        async fn writer(&self, path: &str) -> iceberg::Result<Box<dyn iceberg::io::FileWrite>> {
            let inner = self.inner.writer(path).await?;
            let ordinal = self.state.opened.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(InstrumentedFileWrite {
                inner,
                state: Arc::clone(&self.state),
                ordinal,
                writes_completed: 0,
                paused_once: false,
                closed: false,
            }))
        }

        async fn delete(&self, path: &str) -> iceberg::Result<()> {
            self.inner.delete(path).await
        }

        async fn delete_prefix(&self, path: &str) -> iceberg::Result<()> {
            self.inner.delete_prefix(path).await
        }

        async fn delete_stream(
            &self,
            paths: futures_util::stream::BoxStream<'static, String>,
        ) -> iceberg::Result<()> {
            self.inner.delete_stream(paths).await
        }

        async fn list(
            &self,
            path: &str,
            recursive: bool,
        ) -> iceberg::Result<
            futures_util::stream::BoxStream<'static, iceberg::Result<iceberg::io::ListEntry>>,
        > {
            self.inner.list(path, recursive).await
        }

        fn new_input(&self, path: &str) -> iceberg::Result<iceberg::io::InputFile> {
            self.inner.new_input(path)
        }

        fn new_output(&self, path: &str) -> iceberg::Result<iceberg::io::OutputFile> {
            Ok(iceberg::io::OutputFile::new(
                Arc::new(self.clone()),
                path.to_owned(),
            ))
        }
    }

    /// Factory building [`InstrumentedMultipartStorage`] for upload lifecycle tests.
    #[derive(Debug, Clone)]
    struct InstrumentedMultipartStorageFactory {
        /// Shared upload lifecycle probe state.
        state: Arc<MultipartProbeState>,
    }

    impl serde::Serialize for InstrumentedMultipartStorageFactory {
        fn serialize<S: serde::Serializer>(&self, _s: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("test-only factory"))
        }
    }

    impl<'de> serde::Deserialize<'de> for InstrumentedMultipartStorageFactory {
        fn deserialize<D: serde::Deserializer<'de>>(_d: D) -> Result<Self, D::Error> {
            Err(serde::de::Error::custom("test-only factory"))
        }
    }

    #[typetag::serde]
    impl iceberg::io::StorageFactory for InstrumentedMultipartStorageFactory {
        fn build(
            &self,
            config: &iceberg::io::StorageConfig,
        ) -> iceberg::Result<Arc<dyn iceberg::io::Storage>> {
            let inner = LocalFsStorageFactory.build(config)?;
            Ok(Arc::new(InstrumentedMultipartStorage {
                inner,
                state: Arc::clone(&self.state),
            }))
        }
    }

    /// Cancellation and sibling upload failure while multiple uploads are in
    /// flight must drain every already-started upload cleanly to `close()` so
    /// zero multipart writers are abandoned on drop.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or if any started multipart upload is
    /// dropped without `close()` or leaks scratch bytes.
    #[tokio::test]
    async fn vortex_rewrite_drains_started_uploads_cleanly_on_cancellation_and_sibling_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let spill = tempfile::tempdir().expect("spill");
        let tenant = test_tenant();

        let schema = IcebergSchema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                Arc::new(NestedField::required(
                    1,
                    "ts",
                    Type::Primitive(PrimitiveType::Timestamp),
                )),
                Arc::new(NestedField::required(
                    2,
                    "payload",
                    Type::Primitive(PrimitiveType::String),
                )),
            ])
            .build()
            .expect("schema");
        let arrow_schema =
            Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

        let mut tasks = Vec::new();
        let mut state_rng = 0x1234_5678_9ABC_DEF0_u64;
        for file_idx in 0..4_usize {
            let mut ts_vals = Vec::with_capacity(512);
            let mut payloads = Vec::with_capacity(512);
            for row_idx in 0..512_usize {
                ts_vals.push(
                    1_700_000_000_000_000 + i64::try_from(file_idx * 512 + row_idx).expect("i64"),
                );
                let mut s = String::with_capacity(128);
                for _ in 0..8 {
                    state_rng ^= state_rng << 13;
                    state_rng ^= state_rng >> 7;
                    state_rng ^= state_rng << 17;
                    let _ = std::fmt::Write::write_fmt(&mut s, format_args!("{state_rng:016x}"));
                }
                payloads.push(s);
            }
            let payload_refs: Vec<&str> = payloads.iter().map(String::as_str).collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&arrow_schema),
                vec![
                    Arc::new(TimestampMicrosecondArray::from(ts_vals)),
                    Arc::new(StringArray::from(payload_refs)),
                ],
            )
            .expect("batch");
            let path = dir
                .path()
                .join(format!("upload_drain_{file_idx:02}.vortex"));
            let uri = path.to_string_lossy().into_owned();
            let len = write_vortex_fixture(&path, &batch, tenant, &uri);
            tasks.push(vortex_scan_task(
                uri,
                len,
                Arc::new(schema.clone()),
                None,
                None,
                None,
                Some(1),
            ));
        }

        let sort_order = SortOrder::builder()
            .with_order_id(1)
            .with_sort_field(SortField {
                source_id: 1,
                transform: Transform::Identity,
                direction: SortDirection::Ascending,
                null_order: NullOrder::First,
            })
            .build(&schema)
            .expect("sort order");
        let build_table = |probe: Arc<MultipartProbeState>| {
            let metadata = TableMetadataBuilder::new(
                schema.clone(),
                UnboundPartitionSpec::builder().build(),
                sort_order.clone(),
                dir.path().to_string_lossy().into_owned(),
                FormatVersion::V2,
                HashMap::new(),
            )
            .expect("builder")
            .build()
            .expect("metadata")
            .metadata;
            let file_io = FileIOBuilder::new(Arc::new(InstrumentedMultipartStorageFactory {
                state: probe,
            }))
            .build();
            Table::builder()
                .file_io(file_io)
                .metadata(metadata)
                .identifier(TableIdent::from_strs(["ns", "upload_drain"]).expect("ident"))
                .readonly(true)
                .runtime(iceberg::Runtime::current())
                .disable_cache()
                .build()
                .expect("table")
        };

        // Scenario A: external cancellation while >= 2 uploads are active.
        let probe_cancel = MultipartProbeState::new(None);
        let table_cancel = build_table(Arc::clone(&probe_cancel));
        let policy = test_policy(&table_cancel, 64 * 1024);
        let mut plan = CompactionPlan::new(FileGroup::new(tasks.clone()), "main", 1);
        plan.file_group.executor_parallelism = 2;
        let attempt_id = Uuid::now_v7();
        let observer = Arc::new(ForgeRewriteObserver::new());
        let cancel = CancellationToken::new();
        let (context, forge) = test_managed_context(
            attempt_id,
            &cancel,
            Arc::clone(&observer) as Arc<dyn RewriteObserver>,
            spill.path(),
            128 * 1024 * 1024,
        );

        let driver_probe = Arc::clone(&probe_cancel);
        let driver_cancel = cancel.clone();
        let canceller = tokio::spawn(async move {
            while driver_probe.opened.load(Ordering::SeqCst) < 2 {
                driver_probe.started_notify.notified().await;
            }
            driver_cancel.cancel();
            driver_probe.release();
        });

        let cancel_res = rewrite_vortex_plan(VortexRewriteParams {
            plan: &plan,
            table: &table_cancel,
            policy: &policy,
            tenant,
            attempt_id,
            context: &context,
            time_column: "ts",
            bloom_columns: &[],
            shared_onpair_parsers: None,
        })
        .await;
        canceller.await.expect("canceller task");

        assert!(
            matches!(cancel_res, Err(ForgeError::Shutdown)),
            "expected Shutdown on cancellation, got {cancel_res:?}"
        );
        assert!(
            probe_cancel.opened.load(Ordering::SeqCst) >= 2,
            "expected at least 2 active uploads before cancellation"
        );
        assert_eq!(
            probe_cancel.dropped_unclosed.load(Ordering::SeqCst),
            0,
            "no started multipart upload may be dropped without close()"
        );
        assert_eq!(
            probe_cancel.closed.load(Ordering::SeqCst),
            probe_cancel.opened.load(Ordering::SeqCst),
            "every started upload must drain cleanly to close()"
        );
        assert_eq!(forge.scratch().used(), 0);

        // Scenario B: sibling upload failure while another upload is active.
        let probe_fail = MultipartProbeState::new(Some(0));
        let table_fail = build_table(Arc::clone(&probe_fail));
        let attempt_fail = Uuid::now_v7();
        let observer_fail = Arc::new(ForgeRewriteObserver::new());
        let cancel_fail = CancellationToken::new();
        let (ctx_fail, forge_fail) = test_managed_context(
            attempt_fail,
            &cancel_fail,
            Arc::clone(&observer_fail) as Arc<dyn RewriteObserver>,
            spill.path(),
            128 * 1024 * 1024,
        );

        let driver_fail = Arc::clone(&probe_fail);
        let releaser = tokio::spawn(async move {
            while driver_fail.opened.load(Ordering::SeqCst) < 2 {
                driver_fail.started_notify.notified().await;
            }
            driver_fail.release();
        });

        let fail_res = rewrite_vortex_plan(VortexRewriteParams {
            plan: &plan,
            table: &table_fail,
            policy: &policy,
            tenant,
            attempt_id: attempt_fail,
            context: &ctx_fail,
            time_column: "ts",
            bloom_columns: &[],
            shared_onpair_parsers: None,
        })
        .await;
        releaser.await.expect("releaser task");

        assert!(
            matches!(fail_res, Err(ForgeError::Catalog(_))),
            "expected Catalog error on sibling upload failure, got {fail_res:?}"
        );
        assert!(probe_fail.opened.load(Ordering::SeqCst) >= 2);
        assert_eq!(
            probe_fail.dropped_unclosed.load(Ordering::SeqCst),
            0,
            "sibling failure must drain other started uploads instead of dropping them"
        );
        assert_eq!(forge_fail.scratch().used(), 0);
    }

    /// A chunk write error after one successful chunk and a spill-read error
    /// after writer creation must both attempt `writer.close().await` lifecycle
    /// cleanup, withhold the failed output from the handoff while keeping its
    /// ledger entry, drain concurrent sibling uploads cleanly, and return all
    /// scratch charges to zero.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails, if any opened destination writer is
    /// dropped without `close()`, if the original error is not returned, if
    /// ledger entries are missing, or if scratch bytes leak.
    #[tokio::test]
    async fn vortex_rewrite_closes_writer_and_preserves_ledger_on_chunk_write_and_spill_read_errors()
     {
        let dir = tempfile::tempdir().expect("tempdir");
        let spill = tempfile::tempdir().expect("spill");
        let tenant = test_tenant();

        let schema = IcebergSchema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                Arc::new(NestedField::required(
                    1,
                    "ts",
                    Type::Primitive(PrimitiveType::Timestamp),
                )),
                Arc::new(NestedField::required(
                    2,
                    "payload",
                    Type::Primitive(PrimitiveType::String),
                )),
            ])
            .build()
            .expect("schema");
        let arrow_schema =
            Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

        let mut tasks = Vec::new();
        let mut state_rng = 0x55AA_1234_9876_FEDC_u64;
        for file_idx in 0..4_usize {
            let mut ts_vals = Vec::with_capacity(4_096);
            let mut payloads = Vec::with_capacity(4_096);
            for row_idx in 0..4_096_usize {
                ts_vals.push(
                    1_700_000_000_000_000 + i64::try_from(file_idx * 4_096 + row_idx).expect("i64"),
                );
                let mut s = String::with_capacity(256);
                for _ in 0..16 {
                    state_rng ^= state_rng << 13;
                    state_rng ^= state_rng >> 7;
                    state_rng ^= state_rng << 17;
                    let _ = std::fmt::Write::write_fmt(&mut s, format_args!("{state_rng:016x}"));
                }
                payloads.push(s);
            }
            let payload_refs: Vec<&str> = payloads.iter().map(String::as_str).collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&arrow_schema),
                vec![
                    Arc::new(TimestampMicrosecondArray::from(ts_vals)),
                    Arc::new(StringArray::from(payload_refs)),
                ],
            )
            .expect("batch");
            let path = dir
                .path()
                .join(format!("transfer_err_{file_idx:02}.vortex"));
            let uri = path.to_string_lossy().into_owned();
            let len = write_vortex_fixture(&path, &batch, tenant, &uri);
            tasks.push(vortex_scan_task(
                uri,
                len,
                Arc::new(schema.clone()),
                None,
                None,
                None,
                Some(1),
            ));
        }

        let sort_order = SortOrder::builder()
            .with_order_id(1)
            .with_sort_field(SortField {
                source_id: 1,
                transform: Transform::Identity,
                direction: SortDirection::Ascending,
                null_order: NullOrder::First,
            })
            .build(&schema)
            .expect("sort order");
        let build_table = |probe: Arc<MultipartProbeState>| {
            let metadata = TableMetadataBuilder::new(
                schema.clone(),
                UnboundPartitionSpec::builder().build(),
                sort_order.clone(),
                dir.path().to_string_lossy().into_owned(),
                FormatVersion::V2,
                HashMap::new(),
            )
            .expect("builder")
            .build()
            .expect("metadata")
            .metadata;
            let file_io = FileIOBuilder::new(Arc::new(InstrumentedMultipartStorageFactory {
                state: probe,
            }))
            .build();
            Table::builder()
                .file_io(file_io)
                .metadata(metadata)
                .identifier(TableIdent::from_strs(["ns", "transfer_err"]).expect("ident"))
                .readonly(true)
                .runtime(iceberg::Runtime::current())
                .disable_cache()
                .build()
                .expect("table")
        };

        // Scenario A: destination chunk write fails after one successful chunk
        // while a sibling upload is concurrently active.
        let probe_write = MultipartProbeState::with_failures(None, Some(0));
        let table_write = build_table(Arc::clone(&probe_write));
        let policy = test_policy(&table_write, 1024 * 1024);
        let mut plan = CompactionPlan::new(FileGroup::new(tasks.clone()), "main", 1);
        plan.file_group.executor_parallelism = 2;
        let attempt_write = Uuid::now_v7();
        let observer_write = Arc::new(ForgeRewriteObserver::new());
        let cancel_write = CancellationToken::new();
        let (ctx_write, forge_write) = test_managed_context(
            attempt_write,
            &cancel_write,
            Arc::clone(&observer_write) as Arc<dyn RewriteObserver>,
            spill.path(),
            128 * 1024 * 1024,
        );

        let driver_write = Arc::clone(&probe_write);
        let releaser_write = tokio::spawn(async move {
            while driver_write.opened.load(Ordering::SeqCst) < 2 {
                driver_write.started_notify.notified().await;
            }
            driver_write.release();
        });

        let write_res = rewrite_vortex_plan(VortexRewriteParams {
            plan: &plan,
            table: &table_write,
            policy: &policy,
            tenant,
            attempt_id: attempt_write,
            context: &ctx_write,
            time_column: "ts",
            bloom_columns: &[],
            shared_onpair_parsers: None,
        })
        .await;
        releaser_write.await.expect("releaser_write task");

        assert!(
            matches!(write_res, Err(ForgeError::Catalog(_))),
            "expected Catalog error on chunk write failure, got {write_res:?}"
        );
        let write_opened = probe_write.opened.load(Ordering::SeqCst);
        assert!(write_opened >= 2, "expected >= 2 concurrent uploads");
        assert_eq!(
            probe_write.dropped_unclosed.load(Ordering::SeqCst),
            0,
            "chunk write failure must still close the opened writer"
        );
        assert_eq!(
            probe_write.close_attempted.load(Ordering::SeqCst),
            write_opened,
            "every opened upload (including failed writer and siblings) must attempt close()"
        );
        assert!(
            ctx_write.ledger().outputs().len() >= write_opened,
            "ledger must retain OutputOpened entries for every started upload"
        );
        assert_eq!(forge_write.scratch().used(), 0);

        // Scenario B: spill-stream read fails after destination writer creation
        // and first chunk while a sibling upload is concurrently active.
        let probe_read = MultipartProbeState::new(None);
        let table_read = build_table(Arc::clone(&probe_read));
        let attempt_read = Uuid::now_v7();
        let observer_read = Arc::new(ForgeRewriteObserver::new());
        let cancel_read = CancellationToken::new();
        let (ctx_read, forge_read) = test_managed_context(
            attempt_read,
            &cancel_read,
            Arc::clone(&observer_read) as Arc<dyn RewriteObserver>,
            spill.path(),
            128 * 1024 * 1024,
        );
        let metrics_read = Arc::new(VortexRewriteTestMetrics {
            fail_spill_read_after_first_chunk_ordinal: Some(0),
            ..VortexRewriteTestMetrics::default()
        });

        let driver_read = Arc::clone(&probe_read);
        let releaser_read = tokio::spawn(async move {
            while driver_read.opened.load(Ordering::SeqCst) < 2 {
                driver_read.started_notify.notified().await;
            }
            driver_read.release();
        });

        let read_res = rewrite_vortex_plan_inner(
            VortexRewriteParams {
                plan: &plan,
                table: &table_read,
                policy: &policy,
                tenant,
                attempt_id: attempt_read,
                context: &ctx_read,
                time_column: "ts",
                bloom_columns: &[],
                shared_onpair_parsers: None,
            },
            Some(metrics_read),
        )
        .await;
        releaser_read.await.expect("releaser_read task");

        assert!(
            matches!(read_res, Err(ForgeError::Catalog(_))),
            "expected Catalog error on spill read failure, got {read_res:?}"
        );
        let read_opened = probe_read.opened.load(Ordering::SeqCst);
        assert!(read_opened >= 2, "expected >= 2 concurrent uploads");
        assert_eq!(
            probe_read.dropped_unclosed.load(Ordering::SeqCst),
            0,
            "spill read failure after writer creation must still close the opened writer"
        );
        assert_eq!(
            probe_read.close_attempted.load(Ordering::SeqCst),
            read_opened,
            "every opened upload (including spill-read failed writer and siblings) must attempt close()"
        );
        assert!(
            ctx_read.ledger().outputs().len() >= read_opened,
            "ledger must retain OutputOpened entries for every started upload"
        );
        assert_eq!(forge_read.scratch().used(), 0);
    }

    /// Writes a Parquet equality-delete fixture file at `path` for `batch`.
    ///
    /// # Panics
    ///
    /// Panics if creating, writing, or closing the temporary Parquet fixture fails.
    fn write_parquet_fixture(path: &Path, batch: &RecordBatch) {
        let file = std::fs::File::create(path).expect("create parquet fixture");
        let mut writer =
            parquet::arrow::ArrowWriter::try_new(file, batch.schema(), None).expect("writer");
        writer.write(batch).expect("write parquet batch");
        writer.close().expect("close parquet writer");
    }

    /// Equality deletes must be attached strictly through each data task's own
    /// `deletes` list (preserving partition scope in table-scoped rewrites) and
    /// respect Iceberg's strict `delete_seq > data_seq` sequence boundary.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or if equality deletes cross data-file or
    /// sequence-number boundaries.
    #[tokio::test]
    async fn vortex_rewrite_scopes_equality_deletes_per_data_file_and_sequence_number() {
        let dir = tempfile::tempdir().expect("tempdir");
        let spill = tempfile::tempdir().expect("spill");
        let tenant = test_tenant();
        let attempt_id = Uuid::now_v7();

        let schema = IcebergSchema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                Arc::new(NestedField::required(
                    1,
                    "ts",
                    Type::Primitive(PrimitiveType::Timestamp),
                )),
                Arc::new(NestedField::required(
                    2,
                    "part",
                    Type::Primitive(PrimitiveType::String),
                )),
                Arc::new(NestedField::required(
                    3,
                    "key",
                    Type::Primitive(PrimitiveType::Long),
                )),
                Arc::new(NestedField::required(
                    4,
                    "tag",
                    Type::Primitive(PrimitiveType::String),
                )),
            ])
            .build()
            .expect("schema");
        let arrow_schema =
            Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

        let make_batch = |part: &str, tag_prefix: &str, base_ts: i64| {
            RecordBatch::try_new(
                Arc::clone(&arrow_schema),
                vec![
                    Arc::new(TimestampMicrosecondArray::from(vec![base_ts, base_ts + 1])),
                    Arc::new(StringArray::from(vec![part, part])),
                    Arc::new(Int64Array::from(vec![42_i64, 99_i64])),
                    Arc::new(StringArray::from(vec![
                        format!("{tag_prefix}_42"),
                        format!("{tag_prefix}_99"),
                    ])),
                ],
            )
            .expect("batch")
        };

        // Equality delete targeting key = 42 at sequence number 5 (scoped ONLY to part_a).
        let eq_schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Int64, false).with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                "3".to_owned(),
            )])),
        ]));
        let eq_batch = RecordBatch::try_new(eq_schema, vec![Arc::new(Int64Array::from(vec![42]))])
            .expect("eq batch");
        let eq_path = dir.path().join("eq_delete_part_a.parquet");
        write_parquet_fixture(&eq_path, &eq_batch);
        let eq_uri = eq_path.to_string_lossy().into_owned();

        let eq_len = std::fs::metadata(&eq_path).expect("stat eq parquet").len();
        let eq_delete_ref = iceberg::scan::FileScanTaskDeleteFile::builder()
            .with_file_path(eq_uri)
            .with_file_size_in_bytes(eq_len)
            .with_file_type(iceberg::spec::DataContentType::EqualityDeletes)
            .with_partition_spec_id(0)
            .with_equality_ids(Some(vec![3]))
            .with_file_format(DataFileFormat::Parquet)
            .with_record_count(Some(1))
            .with_sequence_number(5)
            .build();

        let make_task = |name: &str,
                         part: &str,
                         tag_prefix: &str,
                         base_ts: i64,
                         data_seq: i64,
                         attach_eq: bool| {
            let path = dir.path().join(format!("{name}.vortex"));
            let uri = path.to_string_lossy().into_owned();
            let len =
                write_vortex_fixture(&path, &make_batch(part, tag_prefix, base_ts), tenant, &uri);
            let mut task = vortex_scan_task(
                uri,
                len,
                Arc::new(schema.clone()),
                Some(Struct::from_iter([Some(Literal::Primitive(
                    PrimitiveLiteral::String(part.to_owned()),
                ))])),
                None,
                None,
                Some(data_seq),
            );
            task.sequence_number = data_seq;
            if attach_eq {
                task.deletes.push(eq_delete_ref.clone());
            }
            task
        };

        // part_a_old (seq=4 < 5, eq attached): key 42 DELETED, key 99 survives.
        // part_a_eq  (seq=5 == 5, eq attached): key 42 SURVIVES (equal seq does not delete).
        // part_a_new (seq=6 > 5, eq attached): key 42 SURVIVES (newer seq does not delete).
        // part_b_old (seq=4 < 5, eq NOT attached): key 42 SURVIVES (other partition).
        let tasks = vec![
            make_task("part_a_old", "part_a", "a_old", 100, 4, true),
            make_task("part_a_eq", "part_a", "a_eq", 200, 5, true),
            make_task("part_a_new", "part_a", "a_new", 300, 6, true),
            make_task("part_b_old", "part_b", "b_old", 400, 4, false),
        ];

        let spec = UnboundPartitionSpec::builder()
            .with_spec_id(0)
            .add_partition_field(2, "part", Transform::Identity)
            .expect("part field")
            .build();
        let sort_order = SortOrder::builder()
            .with_order_id(1)
            .with_sort_field(SortField {
                source_id: 1,
                transform: Transform::Identity,
                direction: SortDirection::Ascending,
                null_order: NullOrder::First,
            })
            .build(&schema)
            .expect("sort order");
        let metadata = TableMetadataBuilder::new(
            schema.clone(),
            spec,
            sort_order,
            dir.path().to_string_lossy().into_owned(),
            FormatVersion::V2,
            HashMap::new(),
        )
        .expect("builder")
        .build()
        .expect("metadata")
        .metadata;
        let table = Table::builder()
            .file_io(local_file_io())
            .metadata(metadata)
            .identifier(TableIdent::from_strs(["ns", "eq_delete_scope"]).expect("ident"))
            .readonly(true)
            .runtime(iceberg::Runtime::current())
            .disable_cache()
            .build()
            .expect("table");

        let mut plan = CompactionPlan::new(FileGroup::new(tasks), "main", 1);
        plan.file_group.executor_parallelism = 2;
        let policy = test_policy(&table, 64 * 1024 * 1024);
        let observer = Arc::new(ForgeRewriteObserver::new());
        let cancel = CancellationToken::new();
        let (context, _forge) = test_managed_context(
            attempt_id,
            &cancel,
            Arc::clone(&observer) as Arc<dyn RewriteObserver>,
            spill.path(),
            64 * 1024 * 1024,
        );

        let outputs = rewrite_vortex_plan(VortexRewriteParams {
            plan: &plan,
            table: &table,
            policy: &policy,
            tenant,
            attempt_id,
            context: &context,
            time_column: "ts",
            bloom_columns: &[],
            shared_onpair_parsers: None,
        })
        .await
        .expect("table-scoped equality delete rewrite must succeed");

        let mut surviving_tags: Vec<String> = Vec::new();
        for df in &outputs {
            for batch in read_vortex_batches(df.file_path(), tenant).await {
                let tags = batch
                    .column_by_name("tag")
                    .expect("tag")
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .expect("tag string");
                for row in 0..batch.num_rows() {
                    surviving_tags.push(tags.value(row).to_owned());
                }
            }
        }
        surviving_tags.sort();
        assert_eq!(
            surviving_tags,
            vec![
                "a_eq_42", "a_eq_99", "a_new_42", "a_new_99", "a_old_99", "b_old_42", "b_old_99",
            ],
            "only part_a_old's key=42 row should be deleted"
        );
    }

    /// Recursive [`SchemaAlignmentPlan`] must align nested `Struct`, `List`,
    /// and `Map` children strictly by Iceberg `PARQUET:field_id` even when
    /// child names are swapped, while preserving parent null validity and
    /// applying compatible leaf casts.
    ///
    /// # Panics
    ///
    /// Panics if Arrow array construction fails or if aligned nested values or
    /// null masks do not match the expected field-ID mapping.
    #[test]
    fn schema_alignment_plan_aligns_nested_struct_list_and_map_by_field_id() {
        let with_id = |name: &str, dt: DataType, nullable: bool, id: i32| {
            Arc::new(
                Field::new(name, dt, nullable).with_metadata(HashMap::from([(
                    PARQUET_FIELD_ID.to_owned(),
                    id.to_string(),
                )])),
            )
        };

        // Source schema:
        //   struct_col (id=1): Struct { a (id=2): Int32, b (id=3): Int32 }
        //   list_col   (id=4): List<Struct { x (id=6): Int32, y (id=7): Int32 } (id=5)>
        //   map_col    (id=8): Map<entries(Struct { key (id=9): Utf8, value (id=10): Struct { p (id=11): Int32, q (id=12): Int32 } })>
        let src_struct_fields = arrow::datatypes::Fields::from(vec![
            with_id("a", DataType::Int32, true, 2),
            with_id("b", DataType::Int32, true, 3),
        ]);
        let src_list_elem_fields = arrow::datatypes::Fields::from(vec![
            with_id("x", DataType::Int32, true, 6),
            with_id("y", DataType::Int32, true, 7),
        ]);
        let src_map_val_fields = arrow::datatypes::Fields::from(vec![
            with_id("p", DataType::Int32, true, 11),
            with_id("q", DataType::Int32, true, 12),
        ]);
        let src_map_entries_field = Arc::new(Field::new(
            "entries",
            DataType::Struct(arrow::datatypes::Fields::from(vec![
                with_id("key", DataType::Utf8, false, 9),
                with_id(
                    "value",
                    DataType::Struct(src_map_val_fields.clone()),
                    true,
                    10,
                ),
            ])),
            false,
        ));
        let source_schema = Arc::new(Schema::new(vec![
            with_id(
                "struct_col",
                DataType::Struct(src_struct_fields.clone()),
                true,
                1,
            ),
            with_id(
                "list_col",
                DataType::List(with_id(
                    "element",
                    DataType::Struct(src_list_elem_fields.clone()),
                    true,
                    5,
                )),
                true,
                4,
            ),
            with_id(
                "map_col",
                DataType::Map(Arc::clone(&src_map_entries_field), false),
                true,
                8,
            ),
        ]));

        // Target schema swaps child names inside every nested struct, widens one
        // leaf (Int32 -> Int64), and adds a nullable field (id=99).
        let tgt_struct_fields = arrow::datatypes::Fields::from(vec![
            with_id("b", DataType::Int64, true, 2), // was `a` (id=2)
            with_id("a", DataType::Int32, true, 3), // was `b` (id=3)
            with_id("added", DataType::Utf8, true, 99),
        ]);
        let tgt_list_elem_fields = arrow::datatypes::Fields::from(vec![
            with_id("y", DataType::Int64, true, 6), // was `x` (id=6)
            with_id("x", DataType::Int32, true, 7), // was `y` (id=7)
        ]);
        let tgt_map_val_fields = arrow::datatypes::Fields::from(vec![
            with_id("q", DataType::Int64, true, 11), // was `p` (id=11)
            with_id("p", DataType::Int32, true, 12), // was `q` (id=12)
        ]);
        let tgt_map_entries_field = Arc::new(Field::new(
            "entries",
            DataType::Struct(arrow::datatypes::Fields::from(vec![
                with_id("key", DataType::Utf8, false, 9),
                with_id("value", DataType::Struct(tgt_map_val_fields), true, 10),
            ])),
            false,
        ));
        let target_schema = Arc::new(Schema::new(vec![
            with_id("struct_col", DataType::Struct(tgt_struct_fields), true, 1),
            with_id(
                "list_col",
                DataType::List(with_id(
                    "element",
                    DataType::Struct(tgt_list_elem_fields),
                    true,
                    5,
                )),
                true,
                4,
            ),
            with_id(
                "map_col",
                DataType::Map(tgt_map_entries_field, false),
                true,
                8,
            ),
        ]));

        // Build 2 rows: row 0 populated, row 1 has NULL parents for struct/list/map.
        let struct_arr = arrow::array::StructArray::try_new(
            src_struct_fields,
            vec![
                Arc::new(arrow::array::Int32Array::from(vec![Some(10), Some(11)])),
                Arc::new(arrow::array::Int32Array::from(vec![Some(20), Some(21)])),
            ],
            Some(arrow::buffer::NullBuffer::from(vec![true, false])),
        )
        .expect("src struct");

        let list_values = arrow::array::StructArray::try_new(
            src_list_elem_fields.clone(),
            vec![
                Arc::new(arrow::array::Int32Array::from(vec![Some(100)])),
                Arc::new(arrow::array::Int32Array::from(vec![Some(200)])),
            ],
            None,
        )
        .expect("list values");
        let list_arr = arrow::array::ListArray::try_new(
            with_id("element", DataType::Struct(src_list_elem_fields), true, 5),
            arrow::buffer::OffsetBuffer::new(arrow::buffer::ScalarBuffer::from(vec![0_i32, 1, 1])),
            Arc::new(list_values),
            Some(arrow::buffer::NullBuffer::from(vec![true, false])),
        )
        .expect("src list");

        let map_val_struct = arrow::array::StructArray::try_new(
            src_map_val_fields,
            vec![
                Arc::new(arrow::array::Int32Array::from(vec![Some(300)])),
                Arc::new(arrow::array::Int32Array::from(vec![Some(400)])),
            ],
            None,
        )
        .expect("map val struct");
        let map_entries = arrow::array::StructArray::try_new(
            match src_map_entries_field.data_type() {
                DataType::Struct(f) => f.clone(),
                _ => unreachable!(),
            },
            vec![
                Arc::new(StringArray::from(vec!["k1"])),
                Arc::new(map_val_struct),
            ],
            None,
        )
        .expect("map entries");
        let map_arr = arrow::array::MapArray::try_new(
            src_map_entries_field,
            arrow::buffer::OffsetBuffer::new(arrow::buffer::ScalarBuffer::from(vec![0_i32, 1, 1])),
            map_entries,
            Some(arrow::buffer::NullBuffer::from(vec![true, false])),
            false,
        )
        .expect("src map");

        let batch = RecordBatch::try_new(
            Arc::clone(&source_schema),
            vec![Arc::new(struct_arr), Arc::new(list_arr), Arc::new(map_arr)],
        )
        .expect("source batch");

        let plan = SchemaAlignmentPlan::new(&source_schema, &target_schema, false);
        let aligned = plan
            .apply(&batch, None)
            .expect("nested alignment must succeed");

        // Verify Struct: target `b` (id=2) got source `a` (10) as Int64; target `a` (id=3) got source `b` (20); row 1 stays NULL.
        let out_struct = aligned.column(0).as_struct();
        assert!(out_struct.is_valid(0));
        assert!(out_struct.is_null(1));
        assert_eq!(
            out_struct
                .column_by_name("b")
                .expect("b")
                .as_primitive::<Int64Type>()
                .value(0),
            10
        );
        assert_eq!(
            out_struct
                .column_by_name("a")
                .expect("a")
                .as_primitive::<arrow::datatypes::Int32Type>()
                .value(0),
            20
        );
        assert!(
            out_struct
                .column_by_name("added")
                .expect("added")
                .is_null(0)
        );

        // Verify List: target `y` (id=6) got source `x` (100) as Int64; target `x` (id=7) got source `y` (200); row 1 stays NULL.
        let out_list = aligned.column(1).as_list::<i32>();
        assert!(out_list.is_valid(0));
        assert!(out_list.is_null(1));
        let out_list_elem = out_list.values().as_struct();
        assert_eq!(
            out_list_elem
                .column_by_name("y")
                .expect("y")
                .as_primitive::<Int64Type>()
                .value(0),
            100
        );
        assert_eq!(
            out_list_elem
                .column_by_name("x")
                .expect("x")
                .as_primitive::<arrow::datatypes::Int32Type>()
                .value(0),
            200
        );

        // Verify Map: target `q` (id=11) got source `p` (300) as Int64; target `p` (id=12) got source `q` (400); row 1 stays NULL.
        let out_map = aligned.column(2).as_map();
        assert!(out_map.is_valid(0));
        assert!(out_map.is_null(1));
        let out_map_val = out_map.values().as_struct();
        assert_eq!(
            out_map_val
                .column_by_name("q")
                .expect("q")
                .as_primitive::<Int64Type>()
                .value(0),
            300
        );
        assert_eq!(
            out_map_val
                .column_by_name("p")
                .expect("p")
                .as_primitive::<arrow::datatypes::Int32Type>()
                .value(0),
            400
        );
    }

    /// Concurrent rewrites with separate [`VortexRewriteTestMetrics`] instances
    /// must track independent peak open partition writers without interfering.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or if concurrent rewrites observe
    /// cross-talk in their per-rewrite peak writer counts.
    #[tokio::test]
    async fn vortex_rewrite_concurrent_rewrites_isolate_peak_writer_metrics() {
        let dir_a = tempfile::tempdir().expect("tempdir a");
        let dir_b = tempfile::tempdir().expect("tempdir b");
        let spill_a = tempfile::tempdir().expect("spill a");
        let spill_b = tempfile::tempdir().expect("spill b");
        let tenant = test_tenant();

        let schema = IcebergSchema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                Arc::new(NestedField::required(
                    1,
                    "ts",
                    Type::Primitive(PrimitiveType::Timestamp),
                )),
                Arc::new(NestedField::required(
                    2,
                    "part_key",
                    Type::Primitive(PrimitiveType::String),
                )),
            ])
            .build()
            .expect("schema");
        let arrow_schema =
            Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

        let build_fixture = |root: &Path, num_parts: usize| {
            let total = num_parts * 8;
            let ts: Vec<i64> = (0..total)
                .map(|i| 1_700_000_000_000_000 + i64::try_from(i).expect("i64"))
                .collect();
            let parts: Vec<String> = (0..total)
                .map(|i| format!("p{:02}", i % num_parts))
                .collect();
            let part_refs: Vec<&str> = parts.iter().map(String::as_str).collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&arrow_schema),
                vec![
                    Arc::new(TimestampMicrosecondArray::from(ts)),
                    Arc::new(StringArray::from(part_refs)),
                ],
            )
            .expect("batch");
            let path = root.join("input.vortex");
            let uri = path.to_string_lossy().into_owned();
            let len = write_vortex_fixture(&path, &batch, tenant, &uri);
            let spec = UnboundPartitionSpec::builder()
                .with_spec_id(0)
                .add_partition_field(2, "part_key", Transform::Identity)
                .expect("field")
                .build();
            let sort_order = SortOrder::builder()
                .with_order_id(1)
                .with_sort_field(SortField {
                    source_id: 1,
                    transform: Transform::Identity,
                    direction: SortDirection::Ascending,
                    null_order: NullOrder::First,
                })
                .build(&schema)
                .expect("sort order");
            let metadata = TableMetadataBuilder::new(
                schema.clone(),
                spec,
                sort_order,
                root.to_string_lossy().into_owned(),
                FormatVersion::V2,
                HashMap::new(),
            )
            .expect("builder")
            .build()
            .expect("meta")
            .metadata;
            let table = Table::builder()
                .file_io(local_file_io())
                .metadata(metadata)
                .identifier(TableIdent::from_strs(["ns", "iso_metrics"]).expect("ident"))
                .readonly(true)
                .runtime(iceberg::Runtime::current())
                .disable_cache()
                .build()
                .expect("table");
            let plan = CompactionPlan::new(
                FileGroup::new(vec![vortex_scan_task(
                    uri,
                    len,
                    Arc::new(schema.clone()),
                    None,
                    None,
                    None,
                    None,
                )]),
                "main",
                1,
            );
            (table, plan)
        };

        let (table_a, plan_a) = build_fixture(dir_a.path(), 1);
        let (table_b, plan_b) = build_fixture(dir_b.path(), 20);
        let policy_a = test_policy(&table_a, 64 * 1024 * 1024);
        let policy_b = test_policy(&table_b, 64 * 1024 * 1024);
        let attempt_a = Uuid::now_v7();
        let attempt_b = Uuid::now_v7();
        let cancel_a = CancellationToken::new();
        let cancel_b = CancellationToken::new();
        let (ctx_a, _forge_a) = test_managed_context(
            attempt_a,
            &cancel_a,
            Arc::new(ForgeRewriteObserver::new()) as Arc<dyn RewriteObserver>,
            spill_a.path(),
            64 * 1024 * 1024,
        );
        let (ctx_b, _forge_b) = test_managed_context(
            attempt_b,
            &cancel_b,
            Arc::new(ForgeRewriteObserver::new()) as Arc<dyn RewriteObserver>,
            spill_b.path(),
            64 * 1024 * 1024,
        );

        let metrics_a = Arc::new(VortexRewriteTestMetrics::default());
        let metrics_b = Arc::new(VortexRewriteTestMetrics::default());

        let (res_a, res_b) = tokio::join!(
            rewrite_vortex_plan_inner(
                VortexRewriteParams {
                    plan: &plan_a,
                    table: &table_a,
                    policy: &policy_a,
                    tenant,
                    attempt_id: attempt_a,
                    context: &ctx_a,
                    time_column: "ts",
                    bloom_columns: &[],
                    shared_onpair_parsers: None,
                },
                Some(Arc::clone(&metrics_a)),
            ),
            rewrite_vortex_plan_inner(
                VortexRewriteParams {
                    plan: &plan_b,
                    table: &table_b,
                    policy: &policy_b,
                    tenant,
                    attempt_id: attempt_b,
                    context: &ctx_b,
                    time_column: "ts",
                    bloom_columns: &[],
                    shared_onpair_parsers: None,
                },
                Some(Arc::clone(&metrics_b)),
            ),
        );

        res_a.expect("rewrite A must succeed");
        res_b.expect("rewrite B must succeed");
        assert_eq!(metrics_a.peak_open_writers.load(Ordering::SeqCst), 1);
        assert_eq!(
            metrics_b.peak_open_writers.load(Ordering::SeqCst),
            MAX_OPEN_PARTITION_WRITERS
        );
        assert_eq!(metrics_a.active_open_writers.load(Ordering::SeqCst), 0);
        assert_eq!(metrics_b.active_open_writers.load(Ordering::SeqCst), 0);
    }

    /// A single-group Vortex rewrite (`plan_input_bytes <= 1.5× target`) routes
    /// parallel scan/sort partitions into one writer with a `1.5×` soft rolling
    /// trigger on the writer's encoded-size estimate: `~1.2× target` data emits
    /// one file with zero stub remainder, while single-group input whose
    /// re-encoded output expands past `1.5× target` still rolls into multiple
    /// files without losing rows.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails, if the single-writer branch is not
    /// selected, if `~1.2×` data produces a stub, if expanding single-group
    /// output fails to roll or loses rows, or if scratch bytes leak.
    #[tokio::test]
    async fn vortex_rewrite_single_group_soft_ceiling_avoids_stubs_and_rolls_above_ceiling() {
        let dir = tempfile::tempdir().expect("tempdir");
        let spill = tempfile::tempdir().expect("spill");
        let tenant = test_tenant();

        let schema = IcebergSchema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                Arc::new(NestedField::required(
                    1,
                    "ts",
                    Type::Primitive(PrimitiveType::Timestamp),
                )),
                Arc::new(NestedField::required(
                    2,
                    "payload",
                    Type::Primitive(PrimitiveType::String),
                )),
            ])
            .build()
            .expect("schema");
        let arrow_schema =
            Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

        let file_count = 4_usize;
        let rows_per_file = 512_usize;
        let mut state = 0xCAFE_BABE_1234_5678_u64;
        let mut tasks = Vec::with_capacity(file_count);
        let mut total_input_bytes = 0_u64;
        for file_idx in 0..file_count {
            let mut ts_vals = Vec::with_capacity(rows_per_file);
            let mut payloads = Vec::with_capacity(rows_per_file);
            for row_idx in 0..rows_per_file {
                ts_vals.push(
                    1_700_000_000_000_000
                        + i64::try_from((rows_per_file - row_idx) * file_count + file_idx)
                            .expect("fits i64"),
                );
                let mut s = String::with_capacity(128);
                for _ in 0..8 {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    let _ = std::fmt::Write::write_fmt(&mut s, format_args!("{state:016x}"));
                }
                payloads.push(s);
            }
            let payload_refs: Vec<&str> = payloads.iter().map(String::as_str).collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&arrow_schema),
                vec![
                    Arc::new(TimestampMicrosecondArray::from(ts_vals)),
                    Arc::new(StringArray::from(payload_refs)),
                ],
            )
            .expect("batch");
            let path = dir.path().join(format!("soft_ceil_{file_idx:02}.vortex"));
            let uri = path.to_string_lossy().into_owned();
            let len = write_vortex_fixture(&path, &batch, tenant, &uri);
            total_input_bytes += len;
            tasks.push(vortex_scan_task(
                uri,
                len,
                Arc::new(schema.clone()),
                None,
                None,
                None,
                Some(1),
            ));
        }

        let sort_order = SortOrder::builder()
            .with_order_id(1)
            .with_sort_field(SortField {
                source_id: 1,
                transform: Transform::Identity,
                direction: SortDirection::Ascending,
                null_order: NullOrder::First,
            })
            .build(&schema)
            .expect("sort order");
        let metadata = TableMetadataBuilder::new(
            schema.clone(),
            UnboundPartitionSpec::builder().build(),
            sort_order,
            dir.path().to_string_lossy().into_owned(),
            FormatVersion::V2,
            HashMap::new(),
        )
        .expect("builder")
        .build()
        .expect("metadata")
        .metadata;
        let table = Table::builder()
            .file_io(local_file_io())
            .metadata(metadata)
            .identifier(TableIdent::from_strs(["ns", "soft_ceiling"]).expect("ident"))
            .readonly(true)
            .runtime(iceberg::Runtime::current())
            .disable_cache()
            .build()
            .expect("table");

        // Case 1: target set so input & output are ~1.2× target (<= 1.5× soft
        // ceiling). Must use 4 parallel scan/sort partitions into 1 writer and
        // emit exactly 1 clean file with zero stub remainder.
        let target_120 = total_input_bytes * 100 / 120;
        let policy_single = test_policy(&table, target_120);
        let mut plan_single = CompactionPlan::new(FileGroup::new(tasks.clone()), "main", 1);
        plan_single.file_group.executor_parallelism = 4;
        let attempt_single = Uuid::now_v7();
        let observer_single = Arc::new(ForgeRewriteObserver::new());
        let cancel_single = CancellationToken::new();
        let (ctx_single, forge_single) = test_managed_context(
            attempt_single,
            &cancel_single,
            Arc::clone(&observer_single) as Arc<dyn RewriteObserver>,
            spill.path(),
            128 * 1024 * 1024,
        );
        let metrics_single = Arc::new(VortexRewriteTestMetrics::default());
        let outputs_single = rewrite_vortex_plan_inner(
            VortexRewriteParams {
                plan: &plan_single,
                table: &table,
                policy: &policy_single,
                tenant,
                attempt_id: attempt_single,
                context: &ctx_single,
                time_column: "ts",
                bloom_columns: &[],
                shared_onpair_parsers: None,
            },
            Some(Arc::clone(&metrics_single)),
        )
        .await
        .expect("single-group rewrite succeeds");
        assert_eq!(metrics_single.scan_partitions.load(Ordering::SeqCst), 4);
        assert_eq!(metrics_single.writer_workers.load(Ordering::SeqCst), 1);
        let sizes: Vec<u64> = outputs_single
            .iter()
            .map(DataFile::file_size_in_bytes)
            .collect();
        assert_eq!(
            outputs_single.len(),
            1,
            "~1.2× target single-group rewrite must emit exactly 1 file with no stub (input={total_input_bytes}, target={target_120}, ceiling={}, outputs={sizes:?})",
            target_120 * 3 / 2
        );
        assert!(
            outputs_single[0].file_size_in_bytes() > target_120,
            "single output ({}) should exceed 1.0× target ({target_120}) without rolling",
            outputs_single[0].file_size_in_bytes()
        );
        assert!(
            outputs_single[0].file_size_in_bytes() <= target_120 * 3 / 2,
            "single output ({}) should stay within 1.5× soft ceiling ({})",
            outputs_single[0].file_size_in_bytes(),
            target_120 * 3 / 2
        );
        assert_eq!(forge_single.scratch().used(), 0);

        // Case 2: keep `plan_input_bytes <= 1.5× target` (staying on the
        // single-writer branch) while schema promotion (`Float32` -> `Float64`
        // across 4 random numeric columns) causes re-encoded output to expand
        // past `1.5× target` and roll cleanly without losing rows.
        let src_expand_schema = IcebergSchema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                Arc::new(NestedField::required(
                    1,
                    "ts",
                    Type::Primitive(PrimitiveType::Timestamp),
                )),
                Arc::new(NestedField::required(
                    2,
                    "f0",
                    Type::Primitive(PrimitiveType::Float),
                )),
                Arc::new(NestedField::required(
                    3,
                    "f1",
                    Type::Primitive(PrimitiveType::Float),
                )),
                Arc::new(NestedField::required(
                    4,
                    "f2",
                    Type::Primitive(PrimitiveType::Float),
                )),
                Arc::new(NestedField::required(
                    5,
                    "f3",
                    Type::Primitive(PrimitiveType::Float),
                )),
            ])
            .build()
            .expect("source expand schema");
        let dst_expand_schema = IcebergSchema::builder()
            .with_schema_id(1)
            .with_fields(vec![
                Arc::new(NestedField::required(
                    1,
                    "ts",
                    Type::Primitive(PrimitiveType::Timestamp),
                )),
                Arc::new(NestedField::required(
                    2,
                    "f0",
                    Type::Primitive(PrimitiveType::Double),
                )),
                Arc::new(NestedField::required(
                    3,
                    "f1",
                    Type::Primitive(PrimitiveType::Double),
                )),
                Arc::new(NestedField::required(
                    4,
                    "f2",
                    Type::Primitive(PrimitiveType::Double),
                )),
                Arc::new(NestedField::required(
                    5,
                    "f3",
                    Type::Primitive(PrimitiveType::Double),
                )),
            ])
            .build()
            .expect("target expand schema");
        let src_expand_arrow =
            Arc::new(iceberg::arrow::schema_to_arrow_schema(&src_expand_schema).expect("arrow"));

        let expand_rows_per_file = 4_096_usize;
        let mut expand_tasks = Vec::with_capacity(file_count);
        let mut total_expand_input_bytes = 0_u64;
        let mut rng_f = 0xDEAD_BEEF_1357_2468_u64;
        let mut next_f32 = || -> f32 {
            rng_f ^= rng_f << 13;
            rng_f ^= rng_f >> 7;
            rng_f ^= rng_f << 17;
            let bits = u32::try_from(rng_f & 0xFFFF_FFFF).expect("masked u32");
            // Keep finite non-NaN IEEE-754 floats spanning mantissa bits so
            // Vortex cannot trivially bitpack or RLE-compress them.
            f32::from_bits((bits & 0x007F_FFFF) | 0x3F80_0000)
        };
        for file_idx in 0..file_count {
            let mut ts_vals = Vec::with_capacity(expand_rows_per_file);
            let mut f0 = Vec::with_capacity(expand_rows_per_file);
            let mut f1 = Vec::with_capacity(expand_rows_per_file);
            let mut f2 = Vec::with_capacity(expand_rows_per_file);
            let mut f3 = Vec::with_capacity(expand_rows_per_file);
            for row_idx in 0..expand_rows_per_file {
                ts_vals.push(
                    1_700_000_000_000_000
                        + i64::try_from((expand_rows_per_file - row_idx) * file_count + file_idx)
                            .expect("fits i64"),
                );
                f0.push(next_f32());
                f1.push(next_f32());
                f2.push(next_f32());
                f3.push(next_f32());
            }
            let batch = RecordBatch::try_new(
                Arc::clone(&src_expand_arrow),
                vec![
                    Arc::new(TimestampMicrosecondArray::from(ts_vals)),
                    Arc::new(arrow::array::Float32Array::from(f0)),
                    Arc::new(arrow::array::Float32Array::from(f1)),
                    Arc::new(arrow::array::Float32Array::from(f2)),
                    Arc::new(arrow::array::Float32Array::from(f3)),
                ],
            )
            .expect("expand batch");
            let path = dir.path().join(format!("soft_expand_{file_idx:02}.vortex"));
            let uri = path.to_string_lossy().into_owned();
            let len = write_vortex_fixture(&path, &batch, tenant, &uri);
            total_expand_input_bytes += len;
            expand_tasks.push(vortex_scan_task(
                uri,
                len,
                Arc::new(src_expand_schema.clone()),
                None,
                None,
                None,
                Some(1),
            ));
        }

        let expand_sort = SortOrder::builder()
            .with_order_id(1)
            .with_sort_field(SortField {
                source_id: 1,
                transform: Transform::Identity,
                direction: SortDirection::Ascending,
                null_order: NullOrder::First,
            })
            .build(&dst_expand_schema)
            .expect("expand sort order");
        let expand_metadata = TableMetadataBuilder::new(
            dst_expand_schema,
            UnboundPartitionSpec::builder().build(),
            expand_sort,
            dir.path().to_string_lossy().into_owned(),
            FormatVersion::V2,
            HashMap::new(),
        )
        .expect("expand builder")
        .build()
        .expect("expand metadata")
        .metadata;
        let expand_table = Table::builder()
            .file_io(local_file_io())
            .metadata(expand_metadata)
            .identifier(TableIdent::from_strs(["ns", "soft_ceiling_expand"]).expect("ident"))
            .readonly(true)
            .runtime(iceberg::Runtime::current())
            .disable_cache()
            .build()
            .expect("expand table");

        // `target_expand` equals `total_expand_input_bytes`, so
        // `plan_input_bytes == 1.0× target <= 1.5× target` (single-writer
        // branch), while widened Float64 output expands past `1.5× target`.
        let target_expand = total_expand_input_bytes;
        let policy_expand = test_policy(&expand_table, target_expand);
        let mut plan_expand = CompactionPlan::new(FileGroup::new(expand_tasks), "main", 1);
        plan_expand.file_group.executor_parallelism = 4;
        let attempt_expand = Uuid::now_v7();
        let observer_expand = Arc::new(ForgeRewriteObserver::new());
        let cancel_expand = CancellationToken::new();
        let (ctx_expand, forge_expand) = test_managed_context(
            attempt_expand,
            &cancel_expand,
            Arc::clone(&observer_expand) as Arc<dyn RewriteObserver>,
            spill.path(),
            128 * 1024 * 1024,
        );
        let metrics_expand = Arc::new(VortexRewriteTestMetrics::default());
        let outputs_expand = rewrite_vortex_plan_inner(
            VortexRewriteParams {
                plan: &plan_expand,
                table: &expand_table,
                policy: &policy_expand,
                tenant,
                attempt_id: attempt_expand,
                context: &ctx_expand,
                time_column: "ts",
                bloom_columns: &[],
                shared_onpair_parsers: None,
            },
            Some(Arc::clone(&metrics_expand)),
        )
        .await
        .expect("expanding single-group rewrite succeeds");
        assert_eq!(
            metrics_expand.writer_workers.load(Ordering::SeqCst),
            1,
            "expansion test must execute on the single-writer branch"
        );
        assert!(
            outputs_expand.len() >= 2,
            "single-group output expanding past 1.5× target must roll into multiple files, got {}",
            outputs_expand.len()
        );
        let total_rows: u64 = outputs_expand.iter().map(DataFile::record_count).sum();
        assert_eq!(total_rows, (file_count * expand_rows_per_file) as u64);
        assert_eq!(forge_expand.scratch().used(), 0);
    }

    /// Verifies that stratified sampling across multi-domain Vortex input files
    /// spans the full file range uniformly, enforces the hard per-column byte
    /// budget against oversized strings, and produces better compression than
    /// first-file-only training.
    #[tokio::test]
    async fn vortex_rewrite_stratified_onpair_pretrain_beats_first_file_only() {
        // Verify hard byte cap rejects oversized strings before allocating copies.
        let oversized = "x".repeat(2 * 1024 * 1024);
        let arr: arrow::array::ArrayRef = Arc::new(arrow::array::StringArray::from(vec![
            Some("small-a"),
            Some(oversized.as_str()),
            Some("small-b"),
        ]));
        let mut collected = Vec::new();
        let mut total_bytes = 0usize;
        let cap = 16usize;
        collect_utf8_samples(&arr, &DataType::Utf8, &mut collected, &mut total_bytes, cap);
        assert_eq!(collected, vec!["small-a", "small-b"]);
        assert!(
            total_bytes <= cap,
            "collected bytes ({total_bytes}) must never exceed hard cap ({cap})"
        );

        // Verify striding spans the full input range uniformly.
        let strided = stratified_file_indices(200, ONPAIR_STRATIFIED_MAX_FILES);
        assert_eq!(strided.len(), ONPAIR_STRATIFIED_MAX_FILES);
        assert_eq!(strided.first().copied(), Some(0));
        assert_eq!(strided.last().copied(), Some(199));
        assert!(strided.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(stratified_file_indices(5, 64), vec![0, 1, 2, 3, 4]);

        let dir = tempfile::tempdir().expect("tempdir");
        let tenant = DataTenantId::new_v7();
        let file_io = FileIOBuilder::new(Arc::new(LocalFsStorageFactory)).build();
        let iceberg_schema = Arc::new(
            iceberg::spec::Schema::builder()
                .with_fields(vec![Arc::new(iceberg::spec::NestedField::required(
                    1,
                    "url",
                    iceberg::spec::Type::Primitive(iceberg::spec::PrimitiveType::String),
                ))])
                .build()
                .expect("iceberg schema"),
        );
        let schema = Arc::new(Schema::new(vec![
            Field::new("url", DataType::Utf8, false).with_metadata(HashMap::from([(
                PARQUET_FIELD_ID.to_owned(),
                "1".to_owned(),
            )])),
        ]));

        let rows_per_file = 2_048;
        let mut batches = Vec::with_capacity(4);
        let mut tasks = Vec::with_capacity(4);
        for domain in 0..4usize {
            let urls: Vec<String> = (0..rows_per_file)
                .map(|i| match domain {
                    0 => format!(
                        "https://alpha-commerce.example.com/checkout/cart/session-{i:06}/payment?currency=USD&gateway=stripe"
                    ),
                    1 => format!(
                        "https://beta-observability.internal.net/telemetry/traces/kubernetes-pod-{i:06}/opentelemetry-span?cluster=eu-central"
                    ),
                    2 => format!(
                        "https://gamma-media-cdn.cloudfront.org/streaming/hls/manifest/transcode-{i:06}/bitrate-4k-hevc.m3u8?token=sig"
                    ),
                    _ => format!(
                        "https://delta-genomics.research.edu/sequencing/alignment/chromosome-bam-{i:06}/variant-call?pipeline=gatk-v4"
                    ),
                })
                .collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(arrow::array::StringArray::from(urls))],
            )
            .expect("domain batch");
            let path = dir.path().join(format!("domain_{domain:02}.vortex"));
            let uri = format!("file://{}", path.display());
            let len = write_vortex_fixture(&path, &batch, tenant, &uri);
            tasks.push(vortex_scan_task(
                uri,
                len,
                Arc::clone(&iceberg_schema),
                None,
                None,
                None,
                Some(1),
            ));
            batches.push(batch);
        }

        let cancel = CancellationToken::new();
        let stratified =
            pretrain_shared_onpair_parsers(&file_io, &tasks, &schema, tenant, 4, &cancel).await;
        assert!(
            stratified.get("url").is_some(),
            "stratified sampler must pretrain url column"
        );

        let first_only =
            pretrain_shared_onpair_parsers(&file_io, &tasks[..1], &schema, tenant, 1, &cancel)
                .await;
        assert!(
            first_only.get("url").is_some(),
            "single-file sampler must pretrain url column"
        );

        let total_encoded_bytes = |parsers: &Arc<SharedOnPairParsers>| -> usize {
            batches
                .iter()
                .enumerate()
                .map(|(idx, batch)| {
                    let mut writer = BifrostVortexWriter::try_new_with_options(
                        Vec::new(),
                        batch.schema_ref(),
                        &format!("out-{idx}.vortex"),
                        VortexWriterOptions {
                            shared_onpair_parsers: Some(Arc::clone(parsers)),
                            ..Default::default()
                        },
                    )
                    .expect("writer opens");
                    writer.write(batch).expect("write batch");
                    writer.finish(tenant, None).expect("finish").2.len()
                })
                .sum()
        };

        let stratified_bytes = total_encoded_bytes(&stratified);
        let first_only_bytes = total_encoded_bytes(&first_only);
        assert!(
            stratified_bytes < first_only_bytes,
            "stratified multi-file pretraining ({stratified_bytes} B) must beat first-file-only training ({first_only_bytes} B)"
        );
    }

    /// Verifies that two separate [`rewrite_vortex_plan`] calls sharing one
    /// table-scoped [`SharedOnPairParsers`] emit byte-identical `OnPair`
    /// dictionaries across both plans' output files.
    #[tokio::test]
    async fn vortex_rewrite_two_plans_sharing_onpair_parsers_emit_identical_dicts() {
        use vortex::array::serde::SerializedArray;
        use vortex::io::runtime::BlockingRuntime as _;
        use vortex::io::runtime::current::CurrentThreadRuntime;
        use vortex::layout::layouts::flat::Flat;
        use vortex::layout::layouts::zoned::Zoned;
        use vortex_onpair::OnPair;

        /// Recursively collects embedded `OnPair` dictionary bytes from `arr`.
        fn walk_array(arr: &vortex::array::ArrayRef, out: &mut Vec<Vec<u8>>) {
            if let Some(onpair) = arr.as_opt::<OnPair>() {
                out.push(onpair.dict_bytes().as_slice().to_vec());
            }
            for child in arr.children() {
                walk_array(&child, out);
            }
        }

        /// Traverses data/dict layouts under `layout` (skipping zone-map stats)
        /// and collects every `OnPair` dictionary byte slice.
        fn walk_layout(
            layout: &vortex::layout::LayoutRef,
            file: &vortex::file::VortexFile,
            runtime: &CurrentThreadRuntime,
            out: &mut Vec<Vec<u8>>,
        ) {
            if layout.as_opt::<Zoned>().is_some() {
                let data_child = layout.children().expect("zoned").remove(0);
                walk_layout(&data_child, file, runtime, out);
                return;
            }
            if let Some(flat) = layout.as_opt::<Flat>() {
                let seg = runtime
                    .block_on(file.segment_source().request(flat.segment_id()))
                    .expect("segment");
                let parts = if let Some(tree) = flat.array_tree().cloned() {
                    SerializedArray::from_flatbuffer_and_segment(tree, seg).expect("parts")
                } else {
                    SerializedArray::try_from(seg).expect("parts")
                };
                let arr = parts
                    .decode(
                        flat.dtype(),
                        usize::try_from(flat.row_count()).expect("rows"),
                        flat.array_ctx(),
                        file.session(),
                    )
                    .expect("decode");
                walk_array(&arr, out);
                return;
            }
            for child in layout.children().expect("children") {
                walk_layout(&child, file, runtime, out);
            }
        }

        /// Opens the Vortex file at `path` and returns every `OnPair`
        /// dictionary byte slice stored under its `url` column.
        fn collect_url_onpair_dicts(path: &str) -> Vec<Vec<u8>> {
            let runtime = CurrentThreadRuntime::new();
            let session = bifrost_session(runtime.handle());
            let file = runtime
                .block_on(session.open_options().include_metadata().open_path(path))
                .expect("open output vortex");
            let footer = file.footer();
            let idx = footer
                .dtype()
                .as_struct_fields_opt()
                .and_then(|f| f.find("url"))
                .expect("url column");
            let col_layout = footer.layout().children().expect("root")[idx].clone();
            let mut out = Vec::new();
            walk_layout(&col_layout, &file, &runtime, &mut out);
            out
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let spill = tempfile::tempdir().expect("spill");
        let tenant = test_tenant();

        let schema = IcebergSchema::builder()
            .with_schema_id(0)
            .with_fields(vec![
                Arc::new(NestedField::required(
                    1,
                    "ts",
                    Type::Primitive(PrimitiveType::Timestamp),
                )),
                Arc::new(NestedField::required(
                    2,
                    "url",
                    Type::Primitive(PrimitiveType::String),
                )),
            ])
            .build()
            .expect("schema");
        let arrow_schema =
            Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

        let rows_per_file = 2_048_usize;
        let mut plan_tasks = Vec::with_capacity(2);
        for plan_idx in 0..2usize {
            let ts_vals: Vec<i64> = (0..rows_per_file)
                .map(|i| 1_700_000_000_000_000 + i64::try_from(plan_idx * 100_000 + i).unwrap())
                .collect();
            let urls: Vec<String> = (0..rows_per_file)
                .map(|i| {
                    format!(
                        "https://analytics.wyrd.example/v1/plan-{plan_idx}/tenant-{:02}/item-{:06}?region=us-east-1&env=prod",
                        i % 16,
                        plan_idx * 10_000 + i
                    )
                })
                .collect();
            let batch = RecordBatch::try_new(
                Arc::clone(&arrow_schema),
                vec![
                    Arc::new(TimestampMicrosecondArray::from(ts_vals)),
                    Arc::new(StringArray::from(urls)),
                ],
            )
            .expect("batch");
            let path = dir.path().join(format!("plan_in_{plan_idx}.vortex"));
            let uri = path.to_string_lossy().into_owned();
            let len = write_vortex_fixture(&path, &batch, tenant, &uri);
            plan_tasks.push(vortex_scan_task(
                uri,
                len,
                Arc::new(schema.clone()),
                None,
                None,
                None,
                Some(1),
            ));
        }

        let sort_order = SortOrder::builder()
            .with_order_id(1)
            .with_sort_field(SortField {
                source_id: 1,
                transform: Transform::Identity,
                direction: SortDirection::Ascending,
                null_order: NullOrder::First,
            })
            .build(&schema)
            .expect("sort order");
        let metadata = TableMetadataBuilder::new(
            schema.clone(),
            UnboundPartitionSpec::builder().build(),
            sort_order,
            dir.path().to_string_lossy().into_owned(),
            FormatVersion::V2,
            HashMap::new(),
        )
        .expect("builder")
        .build()
        .expect("metadata")
        .metadata;
        let table = Table::builder()
            .file_io(local_file_io())
            .metadata(metadata)
            .identifier(TableIdent::from_strs(["ns", "shared_dict_plans"]).expect("ident"))
            .readonly(true)
            .runtime(iceberg::Runtime::current())
            .disable_cache()
            .build()
            .expect("table");

        let cancel = CancellationToken::new();
        let shared = pretrain_table_onpair_parsers(&table, &plan_tasks, tenant, 2, &cancel).await;
        let expected_dict = shared
            .get("url")
            .expect("url parser pretrained across both plans")
            .dict
            .bytes()
            .to_vec();

        let policy = test_policy(&table, 64 * 1024 * 1024);
        let mut output_paths = Vec::with_capacity(2);
        for task in plan_tasks {
            let plan = CompactionPlan::new(FileGroup::new(vec![task]), "main", 1);
            let attempt = Uuid::now_v7();
            let observer = Arc::new(ForgeRewriteObserver::new());
            let (ctx, _forge) = test_managed_context(
                attempt,
                &cancel,
                Arc::clone(&observer) as Arc<dyn RewriteObserver>,
                spill.path(),
                128 * 1024 * 1024,
            );
            let outputs = rewrite_vortex_plan(VortexRewriteParams {
                plan: &plan,
                table: &table,
                policy: &policy,
                tenant,
                attempt_id: attempt,
                context: &ctx,
                time_column: "ts",
                bloom_columns: &[],
                shared_onpair_parsers: Some(Arc::clone(&shared)),
            })
            .await
            .expect("plan rewrite succeeds");
            assert_eq!(outputs.len(), 1);
            output_paths.push(outputs[0].file_path().to_owned());
        }

        let dicts_0 = collect_url_onpair_dicts(&output_paths[0]);
        let dicts_1 = collect_url_onpair_dicts(&output_paths[1]);
        assert!(!dicts_0.is_empty() && !dicts_1.is_empty());
        for dict in dicts_0.iter().chain(dicts_1.iter()) {
            assert_eq!(
                dict.as_slice(),
                expected_dict.as_slice(),
                "every output file across separate BinPack plans must share byte-identical OnPair dict_bytes"
            );
        }
    }
}
