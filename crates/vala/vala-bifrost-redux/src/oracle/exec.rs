//! `DataFusion` physical sources and scan evidence owned by Oracle.
//!
//! Every table enters `DataFusion` through one disjoint union of its persisted
//! Parquet scan and its live Scribe sources. The persisted scan is
//! `DataFusion`'s own; Wyrd's reader factory proves every footer belongs to
//! the query's tenant before any row is decoded, so a foreign row never
//! reaches a filter, join, aggregate, or limit.

use std::error::Error;
use std::fmt;
#[cfg(test)]
use std::fs::File;
#[cfg(test)]
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use arrow::array::Array;
use arrow::compute::cast;
#[cfg(test)]
use arrow::datatypes::Field;
use arrow::datatypes::{Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use async_trait::async_trait;
#[cfg(test)]
use bytes::Bytes;
use datafusion::catalog::Session;
use datafusion::common::stats::Precision;
use datafusion::common::tree_node::{Transformed, TransformedResult as _, TreeNode as _};
use datafusion::common::{Statistics, plan_err};
use datafusion::config::ConfigOptions;
use datafusion::datasource::listing::PartitionedFile;
#[cfg(test)]
use datafusion::datasource::physical_plan::ParquetSource;
#[cfg(test)]
use datafusion::datasource::physical_plan::parquet::{
    CachedParquetFileReaderFactory, DefaultParquetFileReaderFactory, ParquetFileReaderFactory,
};
use datafusion::datasource::physical_plan::{
    FileGroup, FileScanConfig, FileScanConfigBuilder, FileSource,
};
use datafusion::datasource::source::{DataSource, DataSourceExec};
use datafusion::datasource::{TableProvider, TableType};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::memory_pool::MemoryPool;
use datafusion::execution::object_store::ObjectStoreUrl;
use datafusion::logical_expr::{Expr, TableProviderFilterPushDown};
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_plan::ExecutionPlan;
use datafusion::physical_plan::aggregates::AggregateExec;
use datafusion::physical_plan::joins::{HashJoinExec, SortMergeJoinExec};
#[cfg(test)]
use datafusion::physical_plan::metrics::{Count, MetricType};
use datafusion::physical_plan::metrics::{
    ExecutionPlanMetricsSet, MetricBuilder, MetricValue, MetricsSet,
};
use datafusion::physical_plan::projection::ProjectionExec;
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::physical_plan::union::UnionExec;
use datafusion_datasource::compute_all_files_statistics;
use datafusion_distributed::{
    DistributedLeafExec, WorkerPlanRewriteEvent, WorkerPlanRewriteEventResponse,
    WorkerPlanRewriteHandler,
};
#[cfg(test)]
use futures_util::FutureExt;
#[cfg(test)]
use futures_util::future::BoxFuture;
use futures_util::{StreamExt as _, TryStreamExt};
use iceberg::scan::FileScanTask;
use iceberg_datafusion::IcebergStaticTableProvider;
use iceberg_datafusion::physical_plan::IcebergTableScan;
#[cfg(test)]
use object_store::{ObjectStore, ObjectStoreExt as _};
#[cfg(test)]
use parquet::arrow::arrow_reader::ArrowReaderOptions;
#[cfg(test)]
use parquet::arrow::async_reader::AsyncFileReader;
#[cfg(test)]
use parquet::errors::ParquetError;
#[cfg(test)]
use parquet::file::metadata::ParquetMetaData;
use tokio_util::sync::CancellationToken;
use vortex_datafusion::VortexSource;
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::BifrostError;

use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::catalog::{TimeAxis, TimePrecision};
use crate::scribe::hot_source::StagedSourceLease;
#[cfg(test)]
use crate::storage::RangeCache;
use crate::storage::error_chain_contains_not_found;
use wyrd_spec::vala::api::{QueryClass, WorkerScanStats};

use super::live::LiveScribeExec;
use super::{AuthorizedQueryContext, QueryCatalogError};

#[cfg(feature = "test-support")]
static REMOTE_PARTITION_ATTEMPTS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Resets the production partition-open counter for one isolated journey.
#[cfg(feature = "test-support")]
pub fn reset_remote_partition_attempts_for_test() {
    REMOTE_PARTITION_ATTEMPTS.store(0, std::sync::atomic::Ordering::SeqCst);
}

/// Returns authenticated production partition opens since the last reset.
#[cfg(feature = "test-support")]
#[must_use]
pub fn remote_partition_attempts_for_test() -> u64 {
    REMOTE_PARTITION_ATTEMPTS.load(std::sync::atomic::Ordering::SeqCst)
}

/// Extracts pruning evidence, output rows, and scanned bytes from one scan's
/// `MetricsSet` in a single pass.
///
/// `DataFusion` records every row group it considers as either pruned or
/// matched by statistics; with no predicate every group is matched. The Bloom
/// stage then records only the statistics-kept groups it actually evaluated,
/// skipping groups statistics fully matched and groups without a loaded Bloom
/// filter. The groups read are therefore the statistics matches less the
/// Bloom-pruned groups. Files (or file ranges) its `FilePruner` skipped before
/// opening them are counted separately, so a planned file count can be reduced
/// to the files opened.
fn fold_scan_metrics(metrics: &MetricsSet) -> (PruningEvidence, Option<u64>, Option<u64>) {
    let mut files_pruned = 0_u64;
    let mut statistics_pruned = 0_u64;
    let mut statistics_matched = 0_u64;
    let mut bloom_pruned = 0_u64;
    let mut page_rows_pruned = 0_u64;
    let mut output_rows: Option<u64> = None;
    let mut bytes_scanned: Option<u64> = None;

    for metric in metrics.iter() {
        match metric.value() {
            MetricValue::PruningMetrics {
                name,
                pruning_metrics,
            } => match name.as_ref() {
                "files_ranges_pruned_statistics" => {
                    files_pruned = files_pruned.saturating_add(pruning_metrics.pruned() as u64);
                }
                "row_groups_pruned_statistics" => {
                    statistics_pruned =
                        statistics_pruned.saturating_add(pruning_metrics.pruned() as u64);
                    statistics_matched =
                        statistics_matched.saturating_add(pruning_metrics.matched() as u64);
                }
                "row_groups_pruned_bloom_filter" => {
                    bloom_pruned = bloom_pruned.saturating_add(pruning_metrics.pruned() as u64);
                }
                "page_index_rows_pruned" => {
                    page_rows_pruned =
                        page_rows_pruned.saturating_add(pruning_metrics.pruned() as u64);
                }
                _ => {}
            },
            MetricValue::OutputRows(count) => {
                output_rows = Some(
                    output_rows
                        .unwrap_or(0)
                        .saturating_add(count.value() as u64),
                );
            }
            MetricValue::Count { name, count } if name.as_ref() == "bytes_scanned" => {
                bytes_scanned = Some(
                    bytes_scanned
                        .unwrap_or(0)
                        .saturating_add(count.value() as u64),
                );
            }
            _ => {}
        }
    }

    (
        PruningEvidence {
            files_pruned,
            row_groups_scanned: statistics_matched.saturating_sub(bloom_pruned),
            row_groups_pruned: statistics_pruned.saturating_add(bloom_pruned),
            row_groups_pruned_bloom: bloom_pruned,
            rows_pruned_page_index: page_rows_pruned,
        },
        output_rows,
        bytes_scanned,
    )
}

/// Returns only the [`PruningEvidence`] component extracted by
/// [`fold_scan_metrics`] for one `DataFusion` scan's `MetricsSet`.
fn parquet_pruning(metrics: &MetricsSet) -> PruningEvidence {
    fold_scan_metrics(metrics).0
}

/// Per-mechanism row-group and page pruning evidence of one or more scans.
///
/// `row_groups_pruned` counts every excluded row group whatever excluded it;
/// `row_groups_pruned_bloom` is the subset a Bloom filter excluded after
/// statistics kept it, so statistics-only exclusion is the difference.
/// `rows_pruned_page_index` counts rows skipped inside retained row groups.
/// `files_pruned` counts planned files a scan skipped without opening them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PruningEvidence {
    /// Planned files (or file ranges) `DataFusion`'s `FilePruner` skipped
    /// from their statistics before reading any footer.
    pub(crate) files_pruned: u64,
    /// Row groups read after every row-group pruning mechanism.
    pub(crate) row_groups_scanned: u64,
    /// Row groups excluded by statistics or Bloom filters.
    pub(crate) row_groups_pruned: u64,
    /// Row groups a Bloom filter excluded after statistics retained them.
    pub(crate) row_groups_pruned_bloom: u64,
    /// Rows in retained row groups that page-index selection skipped.
    pub(crate) rows_pruned_page_index: u64,
}

impl PruningEvidence {
    /// Adds `other` into this total, saturating every counter.
    pub(crate) fn add(&mut self, other: Self) {
        self.files_pruned = self.files_pruned.saturating_add(other.files_pruned);
        self.row_groups_scanned = self
            .row_groups_scanned
            .saturating_add(other.row_groups_scanned);
        self.row_groups_pruned = self
            .row_groups_pruned
            .saturating_add(other.row_groups_pruned);
        self.row_groups_pruned_bloom = self
            .row_groups_pruned_bloom
            .saturating_add(other.row_groups_pruned_bloom);
        self.rows_pruned_page_index = self
            .rows_pruned_page_index
            .saturating_add(other.rows_pruned_page_index);
    }
}

/// Physical scan volume reported by every participant of one distributed query.
///
/// A distributed leader's plan has only remote leaves, so its local scan
/// counters are legitimately empty. Each follower reports what its own scans
/// touched on its footer, and this owner sums those across the participant cut
/// so the leader can emit the same scan families a single-node query emits.
///
/// Byte availability is tracked separately from the byte total because absent
/// is not zero: a participant whose sources report no physical IO must not make
/// the query look like it scanned zero bytes of storage that it did read.
#[derive(Debug, Default)]
pub(crate) struct RemoteScanMetrics {
    /// Summed physical bytes across every participant that reported them.
    bytes_scanned: AtomicU64,
    /// Whether at least one participant reported physical bytes at all.
    bytes_available: AtomicBool,
    /// Summed file count across every completed participant.
    files_scanned: AtomicU64,
    /// Summed file-partition count across every completed participant.
    partitions_scanned: AtomicU64,
    /// Summed planned files distributed tasks skipped without opening them.
    ///
    /// Only a distributed fold records it: those files were counted from the
    /// leader's plan, so they are subtracted at terminal aggregation. A live
    /// Scribe footer already reports the files it opened.
    files_pruned: AtomicU64,
    /// Summed retained row groups across every completed participant.
    row_groups_scanned: AtomicU64,
    /// Summed pruned row groups across every completed participant.
    row_groups_pruned: AtomicU64,
    /// Summed Bloom-excluded row groups across every completed participant.
    row_groups_pruned_bloom: AtomicU64,
    /// Summed page-index-skipped rows across every completed participant.
    rows_pruned_page_index: AtomicU64,
}

impl RemoteScanMetrics {
    /// Folds one completed participant's footer evidence into the running total.
    ///
    /// Called once per completed participant: a distributed fold records its
    /// whole cut once, and a live Scribe fragment records its footer or
    /// in-process completion once, when that completion validates.
    pub(super) fn record_footer(&self, stats: WorkerScanStats) {
        if let Some(bytes) = stats.bytes_scanned {
            self.bytes_scanned.fetch_add(bytes, Ordering::Relaxed);
            self.bytes_available.store(true, Ordering::Release);
        }
        self.files_scanned
            .fetch_add(stats.files_scanned, Ordering::Relaxed);
        self.partitions_scanned
            .fetch_add(stats.partitions_scanned, Ordering::Relaxed);
        self.row_groups_scanned
            .fetch_add(stats.row_groups_scanned, Ordering::Relaxed);
        self.row_groups_pruned
            .fetch_add(stats.row_groups_pruned, Ordering::Relaxed);
        self.row_groups_pruned_bloom
            .fetch_add(stats.row_groups_pruned_bloom, Ordering::Relaxed);
        self.rows_pruned_page_index
            .fetch_add(stats.rows_pruned_page_index, Ordering::Relaxed);
    }

    /// Records planned files a completed distributed plan's tasks skipped.
    fn record_pruned_files(&self, files: u64) {
        self.files_pruned.fetch_add(files, Ordering::Relaxed);
    }

    /// Returns the aggregated totals, preserving absent-versus-zero bytes.
    fn terminal_values(&self) -> (Option<u64>, u64, u64) {
        let bytes = self
            .bytes_available
            .load(Ordering::Acquire)
            .then(|| self.bytes_scanned.load(Ordering::Acquire));
        (
            bytes,
            self.files_scanned.load(Ordering::Acquire),
            self.partitions_scanned.load(Ordering::Acquire),
        )
    }

    /// Returns the aggregated per-mechanism pruning totals.
    ///
    /// Reported separately from [`Self::terminal_values`] because pruning
    /// evidence exists only for participants running a Parquet leaf; a cut
    /// with no such participant contributes a true zero, not an absence.
    fn terminal_pruning(&self) -> PruningEvidence {
        PruningEvidence {
            files_pruned: self.files_pruned.load(Ordering::Acquire),
            row_groups_scanned: self.row_groups_scanned.load(Ordering::Acquire),
            row_groups_pruned: self.row_groups_pruned.load(Ordering::Acquire),
            row_groups_pruned_bloom: self.row_groups_pruned_bloom.load(Ordering::Acquire),
            rows_pruned_page_index: self.rows_pruned_page_index.load(Ordering::Acquire),
        }
    }
}

/// Terminal physical scan evidence collected from the executed `DataFusion` plan.
///
/// The collector reads the pinned Parquet `bytes_scanned` metric once after
/// execution has reached a terminal frame. It never substitutes Arrow batch
/// memory for physical IO; non-file sources leave physical bytes unavailable.
#[derive(Debug, Clone, Default)]
pub(crate) struct OracleQueryScanStats {
    /// Physical bytes reported by `DataFusion`'s Parquet scan metric.
    pub(crate) physical_bytes_scanned: Option<u64>,
    /// Rows the executed local file scans produced, from their `output_rows`
    /// metric; `None` when no local scan reported it or a remote scan, whose
    /// participants report no rows, also ran.
    pub(crate) physical_rows_scanned: Option<u64>,
    /// Number of distinct files executed file scan nodes were planned to read,
    /// less what `DataFusion`'s `FilePruner` skipped when opening them.
    pub(crate) files_scanned: u64,
    /// Number of file partitions represented by executed scan nodes.
    pub(crate) partitions_scanned: u64,
    /// Per-mechanism row-group and page pruning across every executed leaf.
    pub(crate) pruning: PruningEvidence,
    /// Shared file-source metric sets retained until terminal stream drain.
    physical_metrics: Vec<ExecutionPlanMetricsSet>,
    /// Participant-reported scan accumulators from every remote scan leaf.
    remote_handles: Vec<Arc<RemoteScanMetrics>>,
    /// Every file location the plan's scans read, across all tasks.
    ///
    /// `DataFusion` lists one file as several byte ranges, and the distributed
    /// planner spreads one file's ranges over several tasks, so files are
    /// counted once by location over the whole plan.
    planned_files: std::collections::HashSet<object_store::path::Path>,
    /// Prevents duplicate terminal aggregation when a stream closes twice.
    finalized: bool,
}

impl OracleQueryScanStats {
    /// Walks one final physical plan and snapshots scan metrics and file counts.
    ///
    /// A `DistributedExec` root's leaves execute on followers, so their file
    /// sources' local metric sets are not retained: that query's bytes and
    /// pruning arrive only through [`record_distributed_scan_metrics`].
    #[must_use]
    pub(crate) fn from_plan(plan: &dyn ExecutionPlan) -> Self {
        let mut stats = Self::default();
        let local_metrics = query_class_for_root(plan) == QueryClass::Interactive;
        Self::visit(plan, local_metrics, &mut stats);
        stats.files_scanned = stats.planned_files.len() as u64;
        stats
    }

    /// Reads the pinned `DataFusion` scan metrics, bytes and output rows, once
    /// after physical execution.
    ///
    /// Files are counted from the plan before execution, and `DataFusion`
    /// skips files whose statistics exclude them only as it opens each one,
    /// so the skipped files are subtracted last. `DataFusion` reports skips per
    /// byte range, not per file, so a file split into several ranges and
    /// skipped is subtracted once per range; the count saturates at zero.
    pub(crate) fn finalize(&mut self) {
        if self.finalized {
            return;
        }
        self.finalized = true;
        let mut total = 0_u64;
        let mut available = false;
        let mut rows: Option<u64> = None;
        for metrics in &self.physical_metrics {
            let metrics = metrics.clone_inner();
            let (pruning, output, scanned) = fold_scan_metrics(&metrics);
            self.pruning.add(pruning);
            if let Some(output) = output {
                rows = Some(rows.unwrap_or(0).saturating_add(output));
            }
            if let Some(scanned) = scanned {
                available = true;
                total = total.saturating_add(scanned);
            }
        }
        if available {
            self.physical_bytes_scanned = Some(total);
        }
        self.physical_rows_scanned = rows.filter(|_| self.remote_handles.is_empty());
        for handle in &self.remote_handles {
            let (bytes, files, partitions) = handle.terminal_values();
            self.files_scanned = self.files_scanned.saturating_add(files);
            self.partitions_scanned = self.partitions_scanned.saturating_add(partitions);
            self.pruning.add(handle.terminal_pruning());
            if let Some(bytes) = bytes {
                available = true;
                total = total.saturating_add(bytes);
            }
        }
        if available {
            self.physical_bytes_scanned = Some(total);
        }
        self.files_scanned = self.files_scanned.saturating_sub(self.pruning.files_pruned);
    }

    /// Records partition count, planned file paths, and optional local metrics
    /// from one [`FileScanConfig`].
    fn record_file_scan_config(config: &FileScanConfig, local_metrics: bool, stats: &mut Self) {
        stats.partitions_scanned = stats
            .partitions_scanned
            .saturating_add(config.file_groups.len() as u64);
        stats.planned_files.extend(
            config
                .file_groups
                .iter()
                .flat_map(FileGroup::iter)
                .map(|file| file.object_meta.location.clone()),
        );
        if local_metrics {
            stats
                .physical_metrics
                .push(config.file_source.metrics().clone());
        }
    }

    /// Visits each physical node exactly once, accumulating leaf scan evidence.
    ///
    /// A network boundary returns its stage plan as a child, and a split leaf
    /// holds one scan per task that `children()` does not return, so its
    /// variants are descended to collect the files and count the partitions
    /// every task was planned to read. `local_metrics` retains each file source's
    /// metric set for [`Self::finalize`]; it is false for a distributed root,
    /// whose scans report through [`record_distributed_scan_metrics`].
    fn visit(plan: &dyn ExecutionPlan, local_metrics: bool, stats: &mut Self) {
        if let Some(source) = plan.downcast_ref::<DataSourceExec>()
            && let Some(config) = source.data_source().downcast_ref::<FileScanConfig>()
        {
            Self::record_file_scan_config(config, local_metrics, stats);
        }
        if let Some(fused) = plan.downcast_ref::<super::fused::FusedScalarAggregateExec>() {
            Self::record_file_scan_config(fused.file_scan_config(), local_metrics, stats);
        }
        if let Some(fused) = plan.downcast_ref::<super::fused::FusedDictGroupExec>() {
            Self::record_file_scan_config(fused.file_scan_config(), local_metrics, stats);
        }
        if let Some(fused) = plan.downcast_ref::<super::fused::FusedDistinctRidersExec>() {
            Self::record_file_scan_config(fused.file_scan_config(), local_metrics, stats);
        }
        if let Some(fused) = plan.downcast_ref::<super::fused::FusedTwoPassTopKExec>() {
            Self::record_file_scan_config(fused.file_scan_config(), local_metrics, stats);
        }
        if let Some(fused) = plan.downcast_ref::<super::fused::FusedUnorderedLimitExec>() {
            Self::record_file_scan_config(fused.file_scan_config(), local_metrics, stats);
        }
        if let Some(top_k) = plan.downcast_ref::<super::fused::VortexTopKScanExec>() {
            Self::record_file_scan_config(top_k.file_scan_config(), local_metrics, stats);
        }
        if let Some(fused) = plan.downcast_ref::<super::vortex_engine::VortexAggregateExec>() {
            Self::record_file_scan_config(fused.file_scan_config(), local_metrics, stats);
        }
        if let Some(source) = plan.downcast_ref::<LiveScribeExec>() {
            stats.remote_handles.push(Arc::clone(source.scan_metrics()));
        }
        if let Some(leaf) = plan.downcast_ref::<DistributedLeafExec>() {
            for variant in leaf.variants() {
                Self::visit(variant.as_ref(), local_metrics, stats);
            }
        }
        for child in plan.children() {
            Self::visit(child.as_ref(), local_metrics, stats);
        }
    }
}

impl OracleQueryScanStats {
    /// Opens one participant-reported accumulator for a distributed plan.
    ///
    /// The Analytical leader's own plan tree contains no executed scan: every
    /// leaf below a stage boundary runs on a follower. This accumulator is the
    /// same one an Interactive remote scan reports through, so terminal
    /// aggregation stays a single path; only the transport that fills it
    /// differs.
    pub(crate) fn open_distributed_scan(&mut self) -> Arc<RemoteScanMetrics> {
        let handle = Arc::new(RemoteScanMetrics::default());
        self.remote_handles.push(Arc::clone(&handle));
        handle
    }
}

/// Derives the admitted query class from one already-built physical root.
///
/// The pinned distributed planner is the only classifier: it returns a
/// `DistributedExec` root exactly when it decided the plan needs cross-node
/// stages, and returns the original non-distributed root otherwise. Reading
/// the exact root type is therefore the whole decision — there is no candidate
/// heuristic, operator allowlist, or second build behind it. A `DistributedExec`
/// nested below some other root is not the planner's verdict for this query and
/// stays `Interactive`.
pub(crate) fn query_class_for_root(plan: &dyn ExecutionPlan) -> QueryClass {
    if plan
        .downcast_ref::<datafusion_distributed::DistributedExec>()
        .is_some()
    {
        QueryClass::Analytical
    } else {
        QueryClass::Interactive
    }
}

/// Folds a completed distributed plan's follower scan metrics into `sink`.
///
/// Upstream ships each task's metrics back to the coordinator over its own
/// coordinator channel once that task finishes, and
/// `rewrite_distributed_plan_with_metrics` waits for all of them before
/// attaching them to the coordinator's plan tree;
/// `aggregate_plan_metrics` then totals every node once by name. Reading them
/// here is what
/// lets the leader stay the single emitter of a leader-owned physical-scan
/// metric while the reads themselves happened elsewhere.
///
/// A plan that is not distributed, or whose metrics never arrive, contributes
/// nothing rather than a fabricated zero.
///
/// # Errors
///
/// Returns the pinned dependency's rewrite error unchanged. The error is the
/// caller's, not this function's, to interpret: the plan it would otherwise
/// have to fall back on never carried the executed stages' counters, so
/// reporting one as this query's physical evidence would be a fabrication.
/// Nothing is recorded into `sink` on that path.
pub(crate) async fn record_distributed_scan_metrics(
    plan: Arc<dyn ExecutionPlan>,
    sink: Arc<RemoteScanMetrics>,
) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
    let with_metrics = datafusion_distributed::rewrite_distributed_plan_with_metrics(
        plan,
        datafusion_distributed::DistributedMetricsFormat::Aggregated,
    )
    .await?;
    let metrics = datafusion_distributed::aggregate_plan_metrics(&with_metrics);
    let pruning = parquet_pruning(&metrics);
    sink.record_footer(WorkerScanStats {
        bytes_scanned: sum_named_count(&metrics, "bytes_scanned"),
        row_groups_scanned: pruning.row_groups_scanned,
        row_groups_pruned: pruning.row_groups_pruned,
        row_groups_pruned_bloom: pruning.row_groups_pruned_bloom,
        rows_pruned_page_index: pruning.rows_pruned_page_index,
        ..WorkerScanStats::default()
    });
    sink.record_pruned_files(pruning.files_pruned);
    Ok(with_metrics)
}

/// Reads the completed plan's own physical shape and retained spill evidence.
///
/// The output sort is identified by carrying the root's own output schema,
/// which is unique for this baseline's projection; zero or several matches
/// return `None` rather than guessing, so a caller can never read a partial
/// sort's metrics as the query's. The plan must already have been executed and
/// its stream dropped: `MetricsSet` values are retained on the node, and an
/// absent metric is distinguishable from a zero one only before execution.
///
/// # Panics
///
/// Does not panic.
pub(crate) fn output_sort_evidence(
    root: &Arc<dyn ExecutionPlan>,
) -> Option<super::analytical::AnalyticalPhysicalEvidence> {
    let mut walk = PhysicalEvidenceWalk::default();
    walk.visit(root, root.schema().as_ref());
    let [sort] = walk.sorts.as_slice() else {
        return None;
    };
    let mut aggregate_group_types: Vec<String> = walk.aggregate_group_types.into_iter().collect();
    aggregate_group_types.sort();
    Some(super::analytical::AnalyticalPhysicalEvidence {
        sort_schema: sort.schema.clone(),
        sort_ordering: sort.ordering.clone(),
        spill_count: sort.spill_count,
        spilled_bytes: sort.spilled_bytes,
        spilled_rows: sort.spilled_rows,
        aggregate_group_types,
        join_build_schemas: walk.join_build_schemas,
    })
}

/// One output sort's identity and retained spill counters.
#[derive(Debug, Clone)]
struct OutputSortNode {
    /// Field names the sort emits, in output order.
    schema: Vec<String>,
    /// Ordering the sort holds, rendered exactly as the plan states it.
    ordering: String,
    /// Times this sort spilled a run to scratch.
    spill_count: u64,
    /// Bytes this sort wrote to scratch.
    spilled_bytes: u64,
    /// Rows this sort wrote to scratch.
    spilled_rows: u64,
}

/// Accumulates one plan's physical shape over a plain `children()` walk.
///
/// A network boundary returns its stage plan as a child, so the walk reaches
/// the stages this process owns, where the output sort and its retained
/// metrics live, and visits every node once.
#[derive(Debug, Default)]
struct PhysicalEvidenceWalk {
    /// Every sort carrying the root's output schema.
    sorts: Vec<OutputSortNode>,
    /// Distinct grouping-column types across every aggregate in the plan.
    aggregate_group_types: std::collections::BTreeSet<String>,
    /// Field names of each equi-join's left-input child, in visit order.
    join_build_schemas: Vec<Vec<String>>,
}

impl PhysicalEvidenceWalk {
    /// Records `node`'s own contribution, then descends into its children.
    fn visit(&mut self, node: &Arc<dyn ExecutionPlan>, schema: &Schema) {
        if let Some(sort) = node.downcast_ref::<SortExec>()
            && sort.schema().fields() == schema.fields()
        {
            // Metrics come from the visited node, never from the downcast one.
            // The distributed metrics rewrite replaces a follower-executed node
            // with a transparent wrapper that delegates its downcast to the
            // original operator: the downcast succeeds, but the operator it
            // yields never executed here and carries an empty `MetricsSet`,
            // while the wrapper holds the counters the follower reported.
            let metrics = node.metrics().unwrap_or_default();
            // Typed first, then by name: a stage that executed on a follower
            // returns its counters through the distributed metrics rewrite,
            // which rebuilds them as plain named counts rather than the typed
            // spill metrics the local accessors recognize. Reading only one of
            // the two forms reports a real spill as zero.
            let named = metrics.aggregate_by_name();
            let spilled = |typed: Option<usize>, name: &str| -> u64 {
                let typed = typed.and_then(|value| u64::try_from(value).ok());
                typed
                    .filter(|value| *value > 0)
                    .or_else(|| sum_named_count(&named, name))
                    .unwrap_or(0)
            };
            self.sorts.push(OutputSortNode {
                schema: field_names(sort.schema().as_ref()),
                ordering: sort.expr().to_string(),
                spill_count: spilled(metrics.spill_count(), "spill_count"),
                spilled_bytes: spilled(metrics.spilled_bytes(), "spilled_bytes"),
                spilled_rows: spilled(metrics.spilled_rows(), "spilled_rows"),
            });
        }
        if let Some(aggregate) = node.downcast_ref::<AggregateExec>() {
            let input = aggregate.input().schema();
            for (expr, _) in aggregate.group_expr().expr() {
                if let Ok(data_type) = expr.data_type(input.as_ref()) {
                    self.aggregate_group_types.insert(data_type.to_string());
                }
            }
        }
        // Both equi-join operators are recorded. Which one a query gets is not
        // a property of the statement: the retained planning shape disables
        // hash joins at the memory floor precisely because `HashJoinExec`
        // cannot spill, so a plan built at the floor carries a sort-merge join
        // instead. Reading only one operator would report a real join as
        // absent on every query the floor shape planned.
        if let Some(join) = node.downcast_ref::<HashJoinExec>() {
            self.join_build_schemas
                .push(field_names(join.left().schema().as_ref()));
        }
        if let Some(join) = node.downcast_ref::<SortMergeJoinExec>() {
            self.join_build_schemas
                .push(field_names(join.left().schema().as_ref()));
        }
        for child in node.children() {
            self.visit(child, schema);
        }
    }
}

/// Renders one schema's field names in output order.
fn field_names(schema: &Schema) -> Vec<String> {
    schema
        .fields()
        .iter()
        .map(|field| field.name().clone())
        .collect()
}

/// Reads one named counter from an aggregated metric set.
fn sum_named_count(metrics: &MetricsSet, name: &str) -> Option<u64> {
    match metrics.sum_by_name(name) {
        Some(MetricValue::Count { count, .. }) => Some(count.value() as u64),
        _ => None,
    }
}

/// Records the exact column closure each Iceberg physical scan is built with.
///
/// The compacted read path is only observable from a journey through its
/// physical byte counter, and that counter cannot separate a broad read from a
/// narrow one on a small data file: the dependency prefetches file tail for
/// Parquet metadata and coalesces nearby byte ranges, so a file below those
/// thresholds is fetched whole whatever columns were asked for. That is a real
/// property of the current reader policy, not of Wyrd's projection, and tuning
/// it is a separate production decision with its own evidence requirements.
///
/// This owner therefore exposes the fact the journey actually needs — which
/// columns the signed closure handed to each file scan, published or hot,
/// as [`hot_file_scan`] builds it — without changing
/// what any metric means and without adding production logging. It exists only
/// under `test-support`; the production build has no recorder and no call site.
#[cfg(feature = "test-support")]
pub mod iceberg_projection_probe {
    use std::sync::Mutex;

    /// Closures observed since the last [`reset`], in scan-construction order.
    ///
    /// `None` is retained rather than skipped: a scan built with no projection
    /// at all is exactly the regression a projection proof must catch, so it
    /// has to be visible to the assertion rather than absent from it.
    static OBSERVED: Mutex<Vec<Option<Vec<String>>>> = Mutex::new(Vec::new());

    /// Discards every previously observed closure.
    ///
    /// A journey calls this immediately before the query it intends to
    /// observe, so the closures it reads back belong to that query alone.
    pub fn reset() {
        if let Ok(mut observed) = OBSERVED.lock() {
            observed.clear();
        }
    }

    /// Returns the closures observed since the last [`reset`].
    #[must_use]
    pub fn observed() -> Vec<Option<Vec<String>>> {
        OBSERVED
            .lock()
            .map(|observed| observed.clone())
            .unwrap_or_default()
    }

    /// Records one file scan's closure as the scan is built.
    pub(super) fn record(projection: Option<&[String]>) {
        if let Ok(mut observed) = OBSERVED.lock() {
            observed.push(projection.map(<[String]>::to_vec));
        }
    }
}

mod hot_files;
mod provider;
mod warehouse_reads;

#[cfg(test)]
pub(super) use hot_files::hot_parquet_scan;
use hot_files::{FileFooters, cached_published_files, hot_file_scan_with_statistics};
pub(crate) use hot_files::{HotFileSource, HotObjects, set_time_bounds};
pub(super) use hot_files::{hot_file_scan, published_files};

#[cfg(test)]
use provider::{
    MAX_SCAN_MEMO_ENTRIES, filter_column_compressed_bytes, filter_referenced_schema,
    normalize_filter_key, projected_compressed_bytes, required_columns_closure, scan_output_names,
    should_admit_cache_writes_for_scan, should_admit_range_cache_writes,
};
pub(crate) use provider::{OracleTableInputs, OracleTableProvider, promote_utf8_to_view};
pub(super) use provider::{project_batch, select_schema_by_name, vortex_scan_concurrency};

#[cfg(test)]
use warehouse_reads::{
    CachedRanges, OracleIcebergStaleObject, TenantParquetReader, TenantParquetReaderFactory,
};
pub(crate) use warehouse_reads::{
    TenantWarehouseReads, is_stale_iceberg_object_error, is_tenant_invariant_error,
};
pub(super) use warehouse_reads::{iceberg_datafusion_error, mark_vortex_stale};

#[cfg(test)]
pub(super) mod tests;
