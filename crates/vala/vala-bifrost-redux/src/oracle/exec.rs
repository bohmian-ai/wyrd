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

/// Domain marker for one authenticated warehouse object lost after cut
/// selection, raised by Iceberg file planning or by the Parquet read.
#[derive(Debug, thiserror::Error)]
#[error("authenticated Iceberg object disappeared after cut selection")]
struct OracleIcebergStaleObject {
    /// Exact typed storage cause retained for diagnostics and downcast proof.
    #[source]
    source: Box<dyn std::error::Error + Send + Sync>,
}

/// Maps an Iceberg scan failure into the `DataFusion` error the scan raises.
///
/// A catalogued [`BifrostError`] in the chain, such as the footer tenant
/// refusal, is raised through [`QueryCatalogError`] so it keeps its identity
/// across peers. Otherwise a typed Iceberg-only stale marker is preserved
/// without classifying adjacent IO.
pub(super) fn iceberg_datafusion_error<E>(error: E) -> DataFusionError
where
    E: Error + Send + Sync + 'static,
{
    if let Some(catalog) = QueryCatalogError::find(&error) {
        QueryCatalogError::external(catalog)
    } else if error_chain_contains_not_found(&error) {
        DataFusionError::External(Box::new(OracleIcebergStaleObject {
            source: Box::new(error),
        }))
    } else {
        DataFusionError::External(Box::new(error))
    }
}

#[cfg(test)]
/// Proves one scanned object's footer names the authenticated tenant.
///
/// This is the one tenant check of the shared Parquet scan: published Iceberg
/// footers, hot objects, and Scribe staged runs all reach it before any row
/// group is decoded. The comparison happens once per opened object, so its
/// cost is independent of row count.
///
/// # Errors
///
/// Returns [`BifrostError::QueryTenantInvariant`] when the footer carries no
/// tenant, more than one tenant, or a tenant other than `tenant`.
fn verify_scanned_footer_tenant(
    metadata: &ParquetMetaData,
    tenant: DataTenantId,
) -> Result<(), BifrostError> {
    crate::parquet::footer::verify_footer_tenant(metadata.file_metadata(), tenant).map_err(
        |detail| {
            tracing::error!(
                detail = %detail,
                "scanned object footer does not prove the authenticated tenant"
            );
            BifrostError::QueryTenantInvariant
        },
    )
}

/// Detects the footer tenant refusal anywhere in an execution error chain.
///
/// [`verify_scanned_footer_tenant`] fails a scan with
/// [`BifrostError::QueryTenantInvariant`] the moment an opened object's footer
/// is missing or names a foreign tenant. That refusal is a security outcome, not a
/// transport failure, so every layer that classifies a stream error must
/// recognize it here rather than collapsing it into a retryable class and
/// losing the reason the query was refused.
pub(crate) fn is_tenant_invariant_error(error: &DataFusionError) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(source) = current {
        if matches!(
            source.downcast_ref::<BifrostError>(),
            Some(BifrostError::QueryTenantInvariant)
        ) {
            return true;
        }
        current = source.source();
    }
    false
}

/// Detects only the marker emitted by authenticated Iceberg object access.
pub(crate) fn is_stale_iceberg_object_error(error: &DataFusionError) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(source) = current {
        if source.downcast_ref::<OracleIcebergStaleObject>().is_some() {
            return true;
        }
        current = source.source();
    }
    false
}

#[cfg(test)]
/// Opens every object an Oracle Parquet scan reads through `DataFusion`'s own
/// reader factory, and proves each footer's tenant before a row is decoded.
///
/// This and the node's byte-range cache are the Wyrd-specific steps of a hot
/// or staged scan; the reads, footer caching, pruning, and decoding are all
/// `DataFusion`'s.
#[derive(Debug)]
struct TenantParquetReaderFactory {
    /// `DataFusion`'s reader factory the objects are opened through.
    inner: Arc<dyn ParquetFileReaderFactory>,
    /// Authenticated tenant every footer must name.
    tenant: DataTenantId,
    /// The node's byte-range cache and the warehouse store it caches, for
    /// warehouse objects only: a staged scratch path can be reused, so staged
    /// scans read uncached.
    ranges: Option<(Arc<RangeCache>, Arc<dyn ObjectStore>)>,
}

#[cfg(test)]
impl ParquetFileReaderFactory for TenantParquetReaderFactory {
    /// Opens `file` through the inner factory behind the tenant check.
    ///
    /// # Errors
    ///
    /// Returns the inner factory's error.
    fn create_reader(
        &self,
        partition_index: usize,
        file: PartitionedFile,
        metadata_size_hint: Option<usize>,
        metrics: &ExecutionPlanMetricsSet,
    ) -> DataFusionResult<Box<dyn AsyncFileReader + Send>> {
        let ranges = self.ranges.as_ref().map(|(cache, store)| CachedRanges {
            cache: Arc::clone(cache),
            store: Arc::clone(store),
            path: file.object_meta.location.clone(),
            scanned: MetricBuilder::new(metrics)
                .with_new_label("filename", file.object_meta.location.to_string())
                .with_type(MetricType::Summary)
                .bytes_counter("bytes_scanned", partition_index),
            present: false,
        });
        Ok(Box::new(TenantParquetReader {
            inner: self
                .inner
                .create_reader(partition_index, file, metadata_size_hint, metrics)?,
            tenant: self.tenant,
            ranges,
        }))
    }
}

#[cfg(test)]
/// One opened object whose footer is tenant-proved when it is loaded.
struct TenantParquetReader {
    /// `DataFusion`'s reader for the object.
    inner: Box<dyn AsyncFileReader + Send>,
    /// Authenticated tenant the footer must name.
    tenant: DataTenantId,
    /// This object's view of the node's byte-range cache, when the object is
    /// a warehouse object on a node with the cache.
    ranges: Option<CachedRanges>,
}

#[cfg(test)]
/// One warehouse object's reads through the node's byte-range cache.
///
/// A cache hit reads no store, so this keeps the two things a store read
/// would have done: it counts the hit's bytes in the scan's `bytes_scanned`,
/// as `DataFusion`'s reader counts every byte it reads, and before its first
/// hit it confirms the object still exists, so a pinned object that vanished
/// still fails the scan as stale instead of being answered from the cache.
struct CachedRanges {
    /// The node's byte-range cache.
    cache: Arc<RangeCache>,
    /// The warehouse store the object lives in.
    store: Arc<dyn ObjectStore>,
    /// The object's path in `store` and in `cache`.
    path: object_store::path::Path,
    /// The scan's `bytes_scanned` for this object, which hits add to.
    scanned: Count,
    /// Whether this reader has confirmed the object exists.
    present: bool,
}

#[cfg(test)]
impl CachedRanges {
    /// Returns the cached bytes of `range`, counting them as scanned, once
    /// the object is confirmed to exist.
    ///
    /// # Errors
    ///
    /// Returns the store's error, marked stale when the object no longer
    /// exists.
    async fn get(&mut self, range: &Range<u64>) -> parquet::errors::Result<Option<Bytes>> {
        let Some(bytes) = self.cache.get(&self.path, range) else {
            return Ok(None);
        };
        if !self.present {
            self.store
                .head(&self.path)
                .await
                .map_err(|error| mark_stale(ParquetError::External(Box::new(error))))?;
            self.present = true;
        }
        self.scanned.add(bytes.len());
        Ok(Some(bytes))
    }
}

#[cfg(test)]
/// Marks a read failure caused by a vanished object as stale.
///
/// A pinned cut can name an object that Forge removed after the cut was
/// chosen. That race is the one failure a caller may replan, so it carries the
/// typed [`OracleIcebergStaleObject`] marker; every other failure is returned
/// unchanged.
fn mark_stale(error: ParquetError) -> ParquetError {
    if error_chain_contains_not_found(&error) {
        ParquetError::External(Box::new(OracleIcebergStaleObject {
            source: Box::new(error),
        }))
    } else {
        error
    }
}

/// Marks a Vortex read failure caused by a vanished object as stale, as
/// [`mark_stale`] does for a Parquet read.
pub(super) fn mark_vortex_stale(error: vortex::error::VortexError) -> vortex::error::VortexError {
    if error_chain_contains_not_found(&error) {
        vortex::error::VortexError::external(OracleIcebergStaleObject {
            source: Box::new(error),
        })
    } else {
        error
    }
}

#[cfg(test)]
impl AsyncFileReader for TenantParquetReader {
    /// Reads one byte range from the range cache, else through the inner
    /// reader, caching what it read.
    ///
    /// # Errors
    ///
    /// The returned future fails with the inner reader's error, marked stale
    /// when the object no longer exists.
    fn get_bytes(&mut self, range: Range<u64>) -> BoxFuture<'_, parquet::errors::Result<Bytes>> {
        async move {
            if let Some(ranges) = &mut self.ranges
                && let Some(bytes) = ranges.get(&range).await?
            {
                return Ok(bytes);
            }
            let bytes = self
                .inner
                .get_bytes(range.clone())
                .await
                .map_err(mark_stale)?;
            let bytes = if let Some(ranges) = &self.ranges {
                ranges.cache.put(&ranges.path, range, bytes)
            } else {
                bytes
            };
            Ok(bytes)
        }
        .boxed()
    }

    /// Reads several byte ranges, each from the range cache when it holds
    /// it; the rest are read together through the inner reader, so its
    /// coalescing still applies, and cached.
    ///
    /// # Errors
    ///
    /// The returned future fails with the inner reader's error, marked stale
    /// when the object no longer exists, or a general error when the inner
    /// reader returns fewer ranges than it was asked for.
    fn get_byte_ranges(
        &mut self,
        ranges: Vec<Range<u64>>,
    ) -> BoxFuture<'_, parquet::errors::Result<Vec<Bytes>>> {
        async move {
            let Some(cached) = &mut self.ranges else {
                return self.inner.get_byte_ranges(ranges).await.map_err(mark_stale);
            };
            let mut found: Vec<Option<Bytes>> = Vec::with_capacity(ranges.len());
            for range in &ranges {
                found.push(cached.get(range).await?);
            }
            let missing: Vec<Range<u64>> = ranges
                .iter()
                .zip(&found)
                .filter(|(_, bytes)| bytes.is_none())
                .map(|(range, _)| range.clone())
                .collect();
            if !missing.is_empty() {
                let read = self
                    .inner
                    .get_byte_ranges(missing.clone())
                    .await
                    .map_err(mark_stale)?;
                let mut read = missing.into_iter().zip(read);
                for slot in found.iter_mut().filter(|slot| slot.is_none()) {
                    let (range, bytes) = read.next().ok_or_else(|| {
                        ParquetError::General(
                            "the object store returned fewer byte ranges than requested".to_owned(),
                        )
                    })?;
                    let bytes = cached.cache.put(&cached.path, range, bytes);
                    *slot = Some(bytes);
                }
            }
            Ok(found.into_iter().flatten().collect())
        }
        .boxed()
    }

    /// Loads the footer through the inner reader and proves its tenant.
    ///
    /// # Errors
    ///
    /// The returned future fails with the inner reader's error (marked stale
    /// when the object no longer exists), or with
    /// [`BifrostError::QueryTenantInvariant`] in its catalog envelope as the
    /// external source when the footer tenant is missing or foreign; the
    /// envelope is what keeps the code when a worker forwards the error.
    fn get_metadata<'a>(
        &'a mut self,
        options: Option<&'a ArrowReaderOptions>,
    ) -> BoxFuture<'a, parquet::errors::Result<Arc<ParquetMetaData>>> {
        async move {
            let metadata = self.inner.get_metadata(options).await.map_err(mark_stale)?;
            verify_scanned_footer_tenant(&metadata, self.tenant).map_err(|error| {
                ParquetError::External(Box::new(super::QueryCatalogError(error)))
            })?;
            Ok(metadata)
        }
        .boxed()
    }
}

/// Reads a tenant's warehouse objects through the node's object store,
/// proving every file's tenant before a row is decoded.
///
/// A distributed stage reaches a worker as protobuf, which carries the scan
/// but never its reads, so the decoded scan would read without the proof;
/// [`Self::bind`] restores the Vortex warehouse reads the leader composed
/// through upstream's [`WorkerPlanRewriteHandler`] seam via
/// [`super::vortex_scan::bind_warehouse_source`] and binds the follower
/// attempt's cancellation token and governed memory pool. Non-Vortex or
/// non-warehouse file scans are rejected closed, so every distributed stage
/// file is proved identically wherever its scan runs.
#[derive(Debug)]
pub(crate) struct TenantWarehouseReads {
    /// The node's warehouse store and footer cache.
    objects: Arc<BifrostIcebergStorage>,
    /// Authenticated tenant every footer must name.
    tenant: DataTenantId,
    /// Follower graph attempt cancellation token wired onto rebound Vortex sources.
    attempt_cancel: CancellationToken,
    /// Follower graph execution memory pool wired onto rebound Vortex sources.
    attempt_pool: Option<Arc<dyn MemoryPool>>,
}

impl TenantWarehouseReads {
    /// Binds the node's warehouse store to one authenticated tenant.
    #[cfg(test)]
    pub(crate) fn new(objects: Arc<BifrostIcebergStorage>, tenant: DataTenantId) -> Self {
        Self::with_attempt(objects, tenant, CancellationToken::new(), None)
    }

    /// Binds the node's warehouse store to one authenticated tenant together
    /// with the follower graph's cancellation token and governed memory pool.
    #[must_use]
    pub(crate) fn with_attempt(
        objects: Arc<BifrostIcebergStorage>,
        tenant: DataTenantId,
        attempt_cancel: CancellationToken,
        attempt_pool: Option<Arc<dyn MemoryPool>>,
    ) -> Self {
        Self {
            objects,
            tenant,
            attempt_cancel,
            attempt_pool,
        }
    }

    /// Builds `DataFusion`'s warehouse reader factory — footer-cached when the
    /// node has a footer cache — behind the tenant proof and the node's
    /// byte-range cache, when it has one. Only the Parquet reference scan
    /// tests read through it.
    #[cfg(test)]
    fn reader_factory(&self) -> Arc<dyn ParquetFileReaderFactory> {
        let store = Arc::clone(self.objects.storage().objects());
        let inner: Arc<dyn ParquetFileReaderFactory> = match self.objects.storage().metadata_cache()
        {
            Some(cache) => Arc::new(CachedParquetFileReaderFactory::new(
                store,
                Arc::clone(cache),
            )),
            None => Arc::new(DefaultParquetFileReaderFactory::new(store)),
        };
        Arc::new(TenantParquetReaderFactory {
            inner,
            tenant: self.tenant,
            ranges: self.objects.storage().data_cache().map(|cache| {
                (
                    Arc::clone(cache),
                    Arc::clone(self.objects.storage().objects()),
                )
            }),
        })
    }

    /// Rebinds every file scan in a decoded stage plan to this tenant's
    /// warehouse reads.
    ///
    /// Only the scan's reads change; its files, projection, predicates, and
    /// partitioning are the ones the coordinator planned.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` plan error when a file scan is not a Vortex scan
    /// of warehouse-relative paths, the only file scan Oracle plans.
    fn bind(&self, plan: Arc<dyn ExecutionPlan>) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        let rebound = plan
            .transform_up(|node| {
                let Some(exec) = node.downcast_ref::<DataSourceExec>() else {
                    return Ok(Transformed::no(node));
                };
                let Some(config) = exec.data_source().downcast_ref::<FileScanConfig>() else {
                    return Ok(Transformed::no(node));
                };
                if config.object_store_url != ObjectStoreUrl::local_filesystem() {
                    return plan_err!("Oracle stages read only warehouse-relative files");
                }
                let Some(vortex) = config.file_source().downcast_ref::<VortexSource>() else {
                    return plan_err!("Oracle stages read only Vortex file scans");
                };
                let mut config = config.clone();
                config.file_source =
                    super::vortex_scan::bind_warehouse_source(vortex, &self.objects, self.tenant);
                let exec = exec.clone().with_data_source(Arc::new(config));
                Ok(Transformed::yes(Arc::new(exec) as Arc<dyn ExecutionPlan>))
            })
            .data()?;
        super::vortex_scan::bind_plan_attempt_context(
            rebound.as_ref(),
            Some(self.attempt_cancel.clone()),
            self.attempt_pool.clone(),
        );
        Ok(rebound)
    }
}

impl WorkerPlanRewriteHandler for TenantWarehouseReads {
    /// Binds a worker's decoded stage plan to this tenant's warehouse reads.
    ///
    /// # Errors
    ///
    /// Returns the [`Self::bind`] refusal, which aborts the stage.
    fn rewrite_worker_plan(
        &self,
        event: WorkerPlanRewriteEvent,
    ) -> DataFusionResult<WorkerPlanRewriteEventResponse> {
        let bound = self.bind(event.plan)?;
        let fused = super::fused::fuse_worker_vortex_plans(bound);
        Ok(WorkerPlanRewriteEventResponse::new(fused))
    }
}

/// Where a hot leaf's Parquet objects live.
pub(crate) enum HotObjects {
    /// Immutable objects under the warehouse, read through the node's storage
    /// owner and footer cache.
    Warehouse(Arc<BifrostIcebergStorage>),
    /// Scribe staged runs on this node's disk. They are rewritable, so their
    /// footers are never cached; the lease, when present, keeps them on disk
    /// for as long as the plan holds its files, and `decode_depot` shares the
    /// pod's pool-governed cross-query decode buffer depot.
    Staged {
        /// Optional lease keeping staged run files pinned on disk.
        lease: Option<Arc<StagedSourceLease>>,
        /// Shared, pool-governed cross-query decode buffer depot.
        decode_depot: Option<crate::resources::DecodeBufferDepot>,
    },
}

/// The Parquet reference scan of `files`: `DataFusion`'s `ParquetSource`
/// behind the tenant reader factory, planned by [`hot_file_scan`]. Tests read
/// it as the Parquet side of the Vortex parity proofs and to exercise the
/// shared leaf planning.
///
/// # Errors
///
/// As [`hot_file_scan`].
#[cfg(test)]
pub(super) fn hot_parquet_scan(
    files: Vec<HotFileSource>,
    objects: HotObjects,
    tenant: DataTenantId,
    schema: &SchemaRef,
    time_column: Option<&str>,
    options: &Arc<ConfigOptions>,
    max_partitions: Option<usize>,
) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
    let factory: Arc<dyn ParquetFileReaderFactory> = match &objects {
        HotObjects::Warehouse(store) => {
            TenantWarehouseReads::new(Arc::clone(store), tenant).reader_factory()
        }
        HotObjects::Staged { .. } => Arc::new(TenantParquetReaderFactory {
            inner: Arc::new(DefaultParquetFileReaderFactory::new(Arc::new(
                datafusion::object_store::local::LocalFileSystem::new(),
            ))),
            tenant,
            ranges: None,
        }),
    };
    let source = ParquetSource::new(Arc::clone(schema))
        .with_table_parquet_options(datafusion::common::config::TableParquetOptions {
            global: options.execution.parquet.clone(),
            ..datafusion::common::config::TableParquetOptions::default()
        })
        .with_parquet_file_reader_factory(factory);
    hot_file_scan(
        Arc::new(source),
        files,
        &objects,
        schema,
        time_column,
        options,
        max_partitions,
    )
}

/// Plans `source` over `files` as one hot leaf, whatever its file format.
///
/// The leader's persisted files, a follower's hot assignment, and a Scribe
/// follower's staged runs all use it. The source owns the read, the footer
/// cache, pruning and the row filter; Wyrd adds only the reader factory that
/// proves every file's tenant. Warehouse locations are made relative to the
/// warehouse, and a staged lease, when present, rides on every file so
/// staged runs stay on disk.
///
/// The leaf splits its files itself, through the same
/// `DataSource::repartitioned` call the optimizer makes, into the session's
/// target partitions capped at `max_partitions`; Oracle sessions disable the
/// optimizer's own file-scan split, which knows only the target. A caller passes the files' row groups when it knows them: a
/// partition whose byte range holds no row group's midpoint reads nothing
/// yet still opens the file and registers its metrics, and those
/// registrations serialize every partition of the query on one lock. Files
/// smaller than `repartition_file_min_size` are grouped whole. Each file's row count,
/// when the manifest records one, is reported as inexact statistics so
/// `DataFusion` decides splitting as it does for a listing table. Inexact,
/// because an exact count lets `DataFusion` answer `count(*)` without opening
/// the file, which would skip that file's footer tenant proof.
///
/// The scan carries no predicate; `DataFusion`'s `FilterPushdown` places the
/// query's predicate in it, and the file pruner then skips a file whose
/// `time_column` bounds (see [`HotFileSource::statistics`]) exclude it.
/// `time_column` is `None` when no file in `files` declares bounds, as for a
/// Scribe follower's staged runs.
///
/// The scan's `ObjectStoreUrl` is the always-registered local one; it is never
/// resolved to a store, because the reader factory carries the real store.
///
/// # Errors
///
/// Returns the `DataFusion` error raised when a warehouse location is outside
/// the warehouse or the file statistics cannot be merged.
pub(super) fn hot_file_scan(
    source: Arc<dyn FileSource>,
    files: Vec<HotFileSource>,
    objects: &HotObjects,
    schema: &SchemaRef,
    time_column: Option<&str>,
    options: &Arc<ConfigOptions>,
    max_partitions: Option<usize>,
) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
    hot_file_scan_with_statistics(
        source,
        files,
        objects,
        schema,
        time_column,
        options,
        (max_partitions, None, None, None),
    )
}

/// Like [`hot_file_scan`], optionally supplying verified `exact_statistics`
/// derived from already tenant-proved cached Vortex footers for an unfiltered,
/// delete-free, published-only scan.
///
/// Whenever `exact_statistics` is `None` (staged runs, hot files, live routes,
/// filtered scans, or any unvalidated footer), all merged statistics remain
/// `Precision::Inexact`.
///
/// # Errors
///
/// Returns the `DataFusion` error raised when a warehouse location is outside
/// the warehouse or the file statistics cannot be merged.
fn hot_file_scan_with_statistics(
    source: Arc<dyn FileSource>,
    files: Vec<HotFileSource>,
    objects: &HotObjects,
    schema: &SchemaRef,
    time_column: Option<&str>,
    options: &Arc<ConfigOptions>,
    (max_partitions, exact_statistics, cached_snapshot, tenant): (
        Option<usize>,
        Option<Statistics>,
        Option<&crate::catalog::CachedPinnedSnapshot>,
        Option<DataTenantId>,
    ),
) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
    #[cfg(feature = "test-support")]
    iceberg_projection_probe::record(Some(
        &schema
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect::<Vec<_>>(),
    ));
    let files = files
        .into_iter()
        .map(|file| {
            let statistics = file.statistics(schema, time_column);
            let size = u64::try_from(file.size_bytes).unwrap_or(u64::MAX);
            let path = match objects {
                HotObjects::Warehouse(store) => store
                    .relativize(&file.location)
                    .map_err(|error| DataFusionError::External(Box::new(error)))?,
                HotObjects::Staged { .. } => file.location.clone(),
            };
            let prepared_index = match (objects, tenant) {
                (HotObjects::Warehouse(store), Some(tenant)) => store
                    .storage()
                    .metadata_cache()
                    .and_then(|cache| {
                        super::vortex_scan::try_get_cached_vortex_file(cache, &path, tenant, size)
                    })
                    .and_then(|cached| {
                        cached.prepared_index().map(|entry| {
                            super::fused::top_k_scan::SharedPreparedFileIndex::from_charged(
                                Arc::clone(entry),
                            )
                        })
                    })
                    .or_else(|| {
                        store
                            .storage()
                            .immutable_file_cache()
                            .and_then(|fc| {
                                fc.get_prepared_index(
                                    &crate::storage::file_cache::PreparedIndexKey {
                                        tenant_id: tenant,
                                        object:
                                            crate::storage::file_cache::ObjectIdentity::from_path(
                                                &path, None,
                                            ),
                                    },
                                )
                            })
                            .map(super::fused::top_k_scan::SharedPreparedFileIndex::from_charged)
                    }),
                _ => None,
            };
            let sort_evidence = cached_snapshot
                .and_then(|snap| snap.sort_order_for_file(&file.location))
                .map(|order| {
                    super::fused::top_k_scan::PartSortEvidence::from_iceberg_sort_order(
                        order,
                        prepared_index,
                    )
                });
            let mut partitioned = PartitionedFile::new(path, size);
            if let Some(statistics) = statistics {
                partitioned = partitioned.with_statistics(Arc::new(statistics));
            }
            if let HotObjects::Staged {
                lease: Some(lease), ..
            } = objects
            {
                partitioned = partitioned.with_extension(Arc::clone(lease));
            }
            if let Some(evidence) = sort_evidence {
                partitioned = partitioned.with_extension(evidence);
            }
            Ok(partitioned)
        })
        .collect::<DataFusionResult<Vec<_>>>()?;
    let partitions = max_partitions
        .map_or(options.execution.target_partitions, |cap| {
            cap.min(options.execution.target_partitions)
        })
        .max(1);
    let mut groups = FileGroup::new(files).split_files(partitions);
    if groups.is_empty() {
        groups.push(FileGroup::new(Vec::new()));
    }
    // Only the file pruner reads a file's exact bounds. Every merged statistic
    // is inexact unless the caller proved every file's cached Vortex footer
    // for an unfiltered, delete-free, published-only scan.
    let (mut groups, inexact_statistics) =
        compute_all_files_statistics(groups, Arc::clone(schema), true, true)?;
    for group in &mut groups {
        if let Some(statistics) = group.statistics_mut() {
            *statistics = std::mem::take(statistics).to_inexact();
        }
    }
    let statistics = exact_statistics.unwrap_or(inexact_statistics);
    let config = FileScanConfigBuilder::new(ObjectStoreUrl::local_filesystem(), source)
        .with_file_groups(groups)
        .with_statistics(statistics)
        .build();
    // The optimizer's own file-scan split, with the capped target.
    let config = config
        .repartitioned(
            partitions,
            options.optimizer.repartition_file_min_size,
            None,
        )?
        .unwrap_or_else(|| Arc::new(config) as Arc<dyn DataSource>);
    Ok(Arc::new(DataSourceExec::new(config)))
}

/// Lists the data files Iceberg plans for the pinned snapshot `scan` names,
/// as sources [`hot_file_scan`] reads exactly like hot files.
///
/// Iceberg only lists the files, planned with the scan's pushed predicate so
/// manifest statistics drop files, reading at most `concurrency` manifests and
/// entries at once. A scan of a table with no snapshot returns no file without
/// building an Iceberg scan.
///
/// Wyrd writes no delete file and no encrypted file. A planned file with
/// either is refused: the reader would ignore its deletes, and an encrypted
/// file would bypass the tenant proof.
///
/// # Errors
///
/// Returns the mapped Iceberg error when file planning fails (a vanished
/// manifest is marked stale), [`BifrostError::QueryTenantInvariant`] for a
/// file with key metadata, and a not-implemented error for a file with deletes.
pub(super) async fn published_files(
    scan: &IcebergTableScan,
    concurrency: usize,
) -> DataFusionResult<Vec<HotFileSource>> {
    // A scan of a table with no snapshot plans no file.
    if scan.snapshot_id().is_none() && scan.table().metadata().current_snapshot().is_none() {
        return Ok(Vec::new());
    }
    // The query is planned against the pinned table's current schema, so the
    // pushed predicate binds there by field id even when the snapshot was
    // committed under an older schema.
    let mut builder = scan
        .table()
        .scan()
        .with_schema_id(scan.table().metadata().current_schema_id())
        .with_concurrency_limit(concurrency);
    if let Some(snapshot_id) = scan.snapshot_id() {
        builder = builder.snapshot_id(snapshot_id);
    }
    if let Some(predicate) = scan.predicates() {
        builder = builder.with_filter(predicate.clone());
    }
    let tasks = builder
        .build()
        .map_err(iceberg_datafusion_error)?
        .plan_files()
        .await
        .map_err(iceberg_datafusion_error)?
        .try_collect::<Vec<FileScanTask>>()
        .await
        .map_err(iceberg_datafusion_error)?;
    if tasks.iter().any(|task| task.key_metadata.is_some()) {
        return Err(QueryCatalogError::external(
            BifrostError::QueryTenantInvariant,
        ));
    }
    if tasks.iter().any(|task| !task.deletes.is_empty()) {
        return Err(DataFusionError::NotImplemented(
            "a published snapshot carries delete files, which Oracle does not apply".to_owned(),
        ));
    }
    Ok(tasks
        .into_iter()
        .map(|task| HotFileSource {
            location: task.data_file_path,
            size_bytes: usize::try_from(task.file_size_in_bytes).unwrap_or(usize::MAX),
            row_count: task.record_count,
            event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                crate::catalog::event_time::EventTimeBoundsDefect::Missing,
            ),
        })
        .collect())
}

/// One validated immutable hot-file source selected by the pinned cut.
#[derive(Debug, Clone)]
pub(crate) struct HotFileSource {
    /// Absolute warehouse location of a hot object, or the local filesystem
    /// path of a Scribe staged run.
    pub(crate) location: String,
    /// The object's exact size, from the manifest or the staged run's file.
    pub(crate) size_bytes: usize,
    /// Exact row count the manifest records, or `None` for a staged run
    /// whose count is not known before its footer is read.
    ///
    /// Reported as inexact statistics, so `DataFusion` decides whether to
    /// split a hot scan as it does for a listing table, and `count(*)` still
    /// opens the file and proves its footer.
    pub(crate) row_count: Option<u64>,
    /// Immutable time-column interval this object declares, or the exact
    /// reason it declares none.
    ///
    /// Carried from the durable `vala.file_list` row so a scan can decide the
    /// file before it is opened. Unusable statistics retain the file.
    pub(crate) event_time: crate::catalog::event_time::EventTimeStatistics,
}

impl HotFileSource {
    /// `DataFusion` statistics for this file under the scan's `schema`, or
    /// `None` when the file declares neither a row count nor usable bounds.
    ///
    /// The row count is inexact, so `count(*)` still opens the file. Bounded
    /// statistics become exact `time_column` min/max through
    /// [`set_time_bounds`], which `DataFusion`'s file pruner requires to skip
    /// the file before its footer is read; [`hot_file_scan`] makes every
    /// merged statistic inexact so only that pruner sees them. A `schema`
    /// without `time_column`, or no `time_column` at all, carries no bounds,
    /// and the file is kept.
    fn statistics(&self, schema: &Schema, time_column: Option<&str>) -> Option<Statistics> {
        let bounds = match (self.event_time, time_column) {
            (
                crate::catalog::event_time::EventTimeStatistics::Bounded {
                    min_micros,
                    max_micros,
                },
                Some(column),
            ) => Some((column, min_micros, max_micros)),
            _ => None,
        };
        if self.row_count.is_none() && bounds.is_none() {
            return None;
        }
        let mut statistics = Statistics::new_unknown(schema);
        let mut populated = false;
        if let Some(rows) = self.row_count {
            statistics.num_rows = Precision::Inexact(usize::try_from(rows).unwrap_or(usize::MAX));
            populated = true;
        }
        if let Some((column, min_micros, max_micros)) = bounds
            && set_time_bounds_checked(&mut statistics, schema, column, min_micros, max_micros)
        {
            populated = true;
        }
        populated.then_some(statistics)
    }
}

/// Records exact min/max of `time_column` in `statistics`, returning whether
/// bounds were applied.
fn set_time_bounds_checked(
    statistics: &mut Statistics,
    schema: &Schema,
    time_column: &str,
    min_micros: i64,
    max_micros: i64,
) -> bool {
    use datafusion::scalar::ScalarValue;
    let Ok(index) = schema.index_of(time_column) else {
        return false;
    };
    let arrow::datatypes::DataType::Timestamp(_, zone) = schema.field(index).data_type() else {
        return false;
    };
    let Some(precision) = TimePrecision::of(schema.field(index).data_type()) else {
        return false;
    };
    let (Some(min), Some(max)) = (
        precision.lower_from_micros(min_micros),
        precision.upper_from_micros(max_micros),
    ) else {
        return false;
    };
    let scalar = |value| match precision {
        TimePrecision::Micros => ScalarValue::TimestampMicrosecond(Some(value), zone.clone()),
        TimePrecision::Nanos => ScalarValue::TimestampNanosecond(Some(value), zone.clone()),
    };
    let column = &mut statistics.column_statistics[index];
    column.min_value = Precision::Exact(scalar(min));
    column.max_value = Precision::Exact(scalar(max));
    true
}

/// Records exact min/max of `time_column` in `statistics`, which describe one
/// container under `schema`, from an inclusive microsecond interval.
///
/// Exact bounds are what `DataFusion`'s pruning requires to exclude a
/// container. A nanosecond column is widened through [`TimePrecision`] to the
/// first and last instant the interval covers, so the injected bounds still
/// contain every stored value. A `schema` whose `time_column` is absent or not
/// a time-column type, or an interval not representable at its precision,
/// leaves `statistics` unchanged, so the container is kept.
pub(crate) fn set_time_bounds(
    statistics: &mut Statistics,
    schema: &Schema,
    time_column: &str,
    min_micros: i64,
    max_micros: i64,
) {
    let _ = set_time_bounds_checked(statistics, schema, time_column, min_micros, max_micros);
}

/// Lists the published data files from a cached immutable Iceberg snapshot,
/// pruning synchronously in memory against each file's recorded Iceberg column
/// bounds without invoking async `iceberg::scan::TableScan::plan_files`.
///
/// Reuses `precomputed_sizer` when the caller already compiled a [`ScanSizer`]
/// for the exact `filters`, avoiding redundant `DFSchema` and `PruningPredicate`
/// construction on hot filtered queries.
///
/// Refuses encrypted files and snapshots carrying delete files identically to
/// [`published_files`]. Any column with NaN counts, missing bounds, or an
/// unsupported type fails open so files are never falsely pruned.
///
/// # Errors
///
/// Returns [`BifrostError::QueryTenantInvariant`] when any data file carries
/// encryption key metadata and a not-implemented error when the snapshot
/// carries delete files.
fn cached_published_files(
    snapshot: &crate::catalog::CachedPinnedSnapshot,
    schema: &SchemaRef,
    filters: &[Expr],
    precomputed_sizer: Option<&crate::scan_sizing::ScanSizer<'_>>,
) -> DataFusionResult<Vec<HotFileSource>> {
    if snapshot.has_key_metadata {
        return Err(QueryCatalogError::external(
            BifrostError::QueryTenantInvariant,
        ));
    }
    if snapshot.has_deletes {
        return Err(DataFusionError::NotImplemented(
            "a published snapshot carries delete files, which Oracle does not apply".to_owned(),
        ));
    }
    if snapshot.data_files.is_empty() {
        return Ok(Vec::new());
    }
    let to_source = |file: &crate::catalog::CachedSnapshotDataFile| HotFileSource {
        location: file.data_file_path.clone(),
        size_bytes: usize::try_from(file.file_size_in_bytes).unwrap_or(usize::MAX),
        row_count: Some(file.record_count),
        event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
            crate::catalog::event_time::EventTimeBoundsDefect::Missing,
        ),
    };
    if filters.is_empty() {
        return Ok(snapshot.data_files.iter().map(to_source).collect());
    }
    let stats = CachedSnapshotPruningStatistics {
        files: &snapshot.data_files,
        schema,
    };
    let keep = if let Some(sizer) = precomputed_sizer {
        sizer.keep_with(&stats)
    } else {
        let scope = crate::scan_sizing::ScanScope {
            columns: Vec::new(),
            filters: filters.to_vec(),
        };
        let sizer = crate::scan_sizing::ScanSizer::new(&scope, schema);
        sizer.keep_with(&stats)
    };
    Ok(snapshot
        .data_files
        .iter()
        .zip(keep)
        .filter(|(_, keep)| *keep)
        .map(|(file, _)| to_source(file))
        .collect())
}

/// Synchronous `DataFusion` [`PruningStatistics`] adapter over cached Iceberg
/// `DataFile` lower/upper bounds and null counts.
struct CachedSnapshotPruningStatistics<'a> {
    /// Cached live data files for one immutable snapshot.
    files: &'a [crate::catalog::CachedSnapshotDataFile],
    /// Physical Arrow schema carrying `PARQUET:field_id` metadata per field.
    schema: &'a SchemaRef,
}

impl CachedSnapshotPruningStatistics<'_> {
    /// Resolves `(field_id, data_type)` for a top-level column in `self.schema`.
    fn column_field(
        &self,
        column: &datafusion::common::Column,
    ) -> Option<(i32, &arrow::datatypes::DataType)> {
        let field = self.schema.field_with_name(&column.name).ok()?;
        let id = field
            .metadata()
            .get("PARQUET:field_id")
            .and_then(|value| value.parse::<i32>().ok())?;
        Some((id, field.data_type()))
    }

    /// Projects one bound map (`lower_bounds` or `upper_bounds`) across all
    /// cached files into an Arrow array, returning `None` if any file reports
    /// NaN values on `field_id` or if the column type is not supported.
    fn bound_array(
        &self,
        column: &datafusion::common::Column,
        upper: bool,
    ) -> Option<arrow::array::ArrayRef> {
        use datafusion::scalar::ScalarValue;
        let (field_id, data_type) = self.column_field(column)?;
        if self
            .files
            .iter()
            .any(|file| file.nan_value_counts.get(&field_id).copied().unwrap_or(0) > 0)
        {
            return None;
        }
        let null_scalar = ScalarValue::try_from(data_type).ok()?;
        let mut scalars = Vec::with_capacity(self.files.len());
        let mut any_present = false;
        for file in self.files {
            let map = if upper {
                &file.upper_bounds
            } else {
                &file.lower_bounds
            };
            match map.get(&field_id) {
                Some(datum) => {
                    let scalar = iceberg_datum_to_scalar(datum, data_type)?;
                    any_present = true;
                    scalars.push(scalar);
                }
                None => scalars.push(null_scalar.clone()),
            }
        }
        if !any_present {
            return None;
        }
        ScalarValue::iter_to_array(scalars).ok()
    }
}

/// Converts a primitive Iceberg [`Datum`](iceberg::spec::Datum) to a
/// `DataFusion` [`ScalarValue`] matching `target`, returning `None` for
/// unsupported or mismatched types so pruning fails open.
fn iceberg_datum_to_scalar(
    datum: &iceberg::spec::Datum,
    target: &arrow::datatypes::DataType,
) -> Option<datafusion::scalar::ScalarValue> {
    use arrow::datatypes::{DataType, TimeUnit};
    use datafusion::scalar::ScalarValue;
    use iceberg::spec::PrimitiveLiteral;

    match (datum.literal(), target) {
        (PrimitiveLiteral::Boolean(v), DataType::Boolean) => Some(ScalarValue::Boolean(Some(*v))),
        (PrimitiveLiteral::Int(v), DataType::Int32) => Some(ScalarValue::Int32(Some(*v))),
        (PrimitiveLiteral::Int(v), DataType::Date32) => Some(ScalarValue::Date32(Some(*v))),
        (PrimitiveLiteral::Long(v), DataType::Int64) => Some(ScalarValue::Int64(Some(*v))),
        (PrimitiveLiteral::Float(v), DataType::Float32) => {
            Some(ScalarValue::Float32(Some(v.into_inner())))
        }
        (PrimitiveLiteral::Double(v), DataType::Float64) => {
            Some(ScalarValue::Float64(Some(v.into_inner())))
        }
        (PrimitiveLiteral::String(v), DataType::Utf8) => Some(ScalarValue::Utf8(Some(v.clone()))),
        (PrimitiveLiteral::String(v), DataType::Utf8View) => {
            Some(ScalarValue::Utf8View(Some(v.clone())))
        }
        (PrimitiveLiteral::String(v), DataType::LargeUtf8) => {
            Some(ScalarValue::LargeUtf8(Some(v.clone())))
        }
        (PrimitiveLiteral::Binary(v), DataType::Binary) => {
            Some(ScalarValue::Binary(Some(v.clone())))
        }
        (PrimitiveLiteral::Binary(v), DataType::FixedSizeBinary(size))
            if i32::try_from(v.len()).ok() == Some(*size) =>
        {
            Some(ScalarValue::FixedSizeBinary(*size, Some(v.clone())))
        }
        (PrimitiveLiteral::Long(v), DataType::Timestamp(TimeUnit::Microsecond, tz))
            if matches!(
                datum.data_type(),
                iceberg::spec::PrimitiveType::Timestamp | iceberg::spec::PrimitiveType::Timestamptz
            ) =>
        {
            Some(ScalarValue::TimestampMicrosecond(Some(*v), tz.clone()))
        }
        (PrimitiveLiteral::Long(v), DataType::Timestamp(TimeUnit::Nanosecond, tz))
            if matches!(
                datum.data_type(),
                iceberg::spec::PrimitiveType::TimestampNs
                    | iceberg::spec::PrimitiveType::TimestamptzNs
            ) =>
        {
            Some(ScalarValue::TimestampNanosecond(Some(*v), tz.clone()))
        }
        _ => None,
    }
}

impl datafusion::common::pruning::PruningStatistics for CachedSnapshotPruningStatistics<'_> {
    fn min_values(&self, column: &datafusion::common::Column) -> Option<arrow::array::ArrayRef> {
        self.bound_array(column, false)
    }

    fn max_values(&self, column: &datafusion::common::Column) -> Option<arrow::array::ArrayRef> {
        self.bound_array(column, true)
    }

    fn num_containers(&self) -> usize {
        self.files.len()
    }

    fn null_counts(&self, column: &datafusion::common::Column) -> Option<arrow::array::ArrayRef> {
        let (field_id, _) = self.column_field(column)?;
        let counts: arrow::array::UInt64Array = self
            .files
            .iter()
            .map(|file| file.null_value_counts.get(&field_id).copied())
            .collect();
        Some(Arc::new(counts))
    }

    fn row_counts(&self) -> Option<arrow::array::ArrayRef> {
        let counts: arrow::array::UInt64Array = self
            .files
            .iter()
            .map(|file| Some(file.record_count))
            .collect();
        Some(Arc::new(counts))
    }

    fn contained(
        &self,
        _column: &datafusion::common::Column,
        _values: &std::collections::HashSet<datafusion::scalar::ScalarValue>,
    ) -> Option<arrow::array::BooleanArray> {
        None
    }
}

/// Complete immutable inputs for constructing one authenticated table provider.
pub(crate) struct OracleTableInputs {
    /// Pinned Iceberg table for the sealed cut.
    pub(crate) table: iceberg::table::Table,
    /// Cached immutable snapshot file list and column bounds from
    /// `BifrostCatalog::materialize_cut`, when available.
    pub(crate) cached_snapshot: Option<Arc<crate::catalog::CachedPinnedSnapshot>>,
    /// The warehouse store every published footer and hot object is read through.
    pub(crate) objects: Arc<BifrostIcebergStorage>,
    /// Leader-local hot files absent from the pinned Iceberg snapshot.
    pub(crate) hot_files: Vec<HotFileSource>,
    /// Authenticated request context whose tenant every scanned footer must name.
    pub(crate) context: AuthorizedQueryContext,
    /// Canonical table name used in security diagnostics.
    pub(crate) table_name: String,
    /// Scribe live routes discovered for this table before planning.
    pub(crate) live: Option<super::live::LiveTableRoutes>,
}

/// Complete physical provider for one authenticated table visibility cut.
pub(crate) struct OracleTableProvider {
    /// Pinned Iceberg provider built from immutable table metadata.
    iceberg: IcebergStaticTableProvider,
    /// Cached immutable snapshot file list and bounds, allowing synchronous
    /// file pruning without invoking async `iceberg::scan::TableScan::plan_files`.
    cached_snapshot: Option<Arc<crate::catalog::CachedPinnedSnapshot>>,
    /// Pinned hot files absent from the selected Iceberg manifest.
    hot_files: Vec<HotFileSource>,
    /// The warehouse store every published footer and hot object is read through.
    objects: Arc<BifrostIcebergStorage>,
    /// Full physical schema, which is also the caller-visible schema.
    physical_schema: SchemaRef,
    /// The table's time axis, read from its own partition spec: the column
    /// whose bounds prune files and live routes and that a zero-column scan
    /// reads for row counts.
    time_axis: TimeAxis,
    /// Authenticated request context whose tenant every scanned footer must name.
    context: AuthorizedQueryContext,
    /// Canonical table name included in scrubbed security diagnostics.
    table: String,
    /// Scribe live routes discovered for this table.
    ///
    /// Discovery runs after the logical plan, so it can list with the query's
    /// own scope; the routes are set once, before the physical plan reads
    /// them in [`TableProvider::scan`].
    live: std::sync::OnceLock<super::live::LiveTableRoutes>,
    /// The files planned per distinct pushed-filter set for this query,
    /// capped at [`MAX_SCAN_MEMO_ENTRIES`].
    ///
    /// Sizing plans each scan's files before the physical plan does; a query
    /// that scans the same table multiple times with different filters (such as
    /// verification joins over `execution_events`) retains up to
    /// [`MAX_SCAN_MEMO_ENTRIES`] filter sets instead of thrashing a single
    /// slot, evicting the oldest entry when full and recomputing cleanly on a
    /// miss.
    planned: std::sync::Mutex<Vec<(Vec<Expr>, Arc<PlannedFiles>)>>,
    /// Single-pass per-file pruning results produced by [`Self::scan_size`]
    /// and consumed by [`Self::persisted_input`], keyed by the pushed filters
    /// and capped at [`MAX_SCAN_MEMO_ENTRIES`].
    ///
    /// Only populated when `scope.filters` introduces no extra above-scan
    /// predicates beyond `pushed`, so a scope-narrowed scan never pollutes
    /// another scan sharing the same pushed filters.
    pruned: std::sync::Mutex<Vec<(Vec<Expr>, PrePrunedPlan)>>,
    /// Set to `true` by [`Self::scan_size`] whenever any candidate file fell
    /// back because its footer or filter metadata segment was not yet cached.
    ///
    /// Used by the physical-plan cache to skip admitting cold, un-prepruned
    /// plans so the subsequent warm query can pre-prune from cached footers
    /// and cache the optimal plan instead.
    cold_sizing: AtomicBool,
}

/// Maximum number of distinct filter-set entries retained in each per-query
/// scan memo (`planned` and `pruned`) on [`OracleTableProvider`].
///
/// Bounding the memo keeps retained file descriptors and footer `Arc`
/// references bounded even for queries with many distinct scans; evicted
/// entries recompute cleanly on a miss.
const MAX_SCAN_MEMO_ENTRIES: usize = 8;

/// Inserts or updates `(key, value)` in a bounded per-query memo, evicting the
/// oldest entry when inserting a new key would exceed [`MAX_SCAN_MEMO_ENTRIES`].
fn insert_bounded_memo<K: PartialEq, V>(memo: &mut Vec<(K, V)>, key: K, value: V) {
    if let Some((_, existing)) = memo.iter_mut().find(|(k, _)| *k == key) {
        *existing = value;
        return;
    }
    if memo.len() >= MAX_SCAN_MEMO_ENTRIES {
        memo.remove(0);
    }
    memo.push((key, value));
}

/// Computes the per-partition Vortex `scan_concurrency` for `files` under
/// `effective_partitions` DataFusion partitions and `repartition_file_min_size`.
///
/// [`hot_file_scan`] runs `FileScanConfig::repartitioned`, which splits files
/// by byte range across all `effective_partitions` whenever the total file
/// bytes meet `repartition_file_min_size`. Setting `scan_concurrency > 1` on
/// top of full DataFusion partitioning over-subscribes CPU cores (for example,
/// 16 partitions × 2 pipelines = 32 pipelines on 16 vCPUs). Intra-file
/// concurrency is therefore enabled only when DataFusion will genuinely execute
/// fewer partitions than `effective_partitions`.
#[must_use]
pub(super) fn vortex_scan_concurrency(
    files: &[HotFileSource],
    effective_partitions: usize,
    repartition_file_min_size: usize,
) -> usize {
    if files.is_empty() || effective_partitions <= 1 {
        return 1;
    }
    let total_bytes = files
        .iter()
        .map(|file| u64::try_from(file.size_bytes).unwrap_or(0))
        .fold(0_u64, u64::saturating_add);
    let min_split_bytes = u64::try_from(repartition_file_min_size).unwrap_or(u64::MAX);
    let planned_partitions = if total_bytes >= min_split_bytes {
        effective_partitions
    } else {
        files.len().min(effective_partitions).max(1)
    };
    if planned_partitions >= effective_partitions {
        1
    } else {
        (effective_partitions / planned_partitions).clamp(1, 4)
    }
}

/// Returns whether a scan whose projected compressed segment bytes total
/// `compressed_scan_bytes` should admit newly read segments into a
/// `RangeCache` with ceiling `cache_limit_bytes`.
///
/// When a scan carries pushed filter predicates whose referenced filter
/// columns total `Some(filter_column_compressed_bytes)`, admission also
/// succeeds when `filter_column_compressed_bytes <= cache_limit_bytes`, even
/// if the full projected column set exceeds `cache_limit_bytes`. Unfiltered
/// scans pass `None` and continue to require
/// `compressed_scan_bytes <= cache_limit_bytes`.
#[must_use]
const fn should_admit_range_cache_writes(
    compressed_scan_bytes: u64,
    filter_column_compressed_bytes: Option<u64>,
    cache_limit_bytes: u64,
) -> bool {
    if compressed_scan_bytes <= cache_limit_bytes {
        return true;
    }
    match filter_column_compressed_bytes {
        Some(filter_bytes) => filter_bytes <= cache_limit_bytes,
        None => false,
    }
}

/// Computes projected compressed segment bytes across `files` using each
/// file's cached [`crate::vortex::evidence::VortexFileSizingSummary`] when
/// available, falling back to full on-disk `size_bytes` when a file's footer
/// summary is unavailable or field-ID resolution is uncertain.
///
/// When `required_schema` carries Iceberg `PARQUET:field_id` metadata on every
/// field, projected field IDs are collected once into a borrowed membership
/// set and resolved against each cached file's sealed `storage_schema` so
/// renamed columns still map to their original footer summary names. When
/// `required_schema` carries no field IDs, column names are matched directly
/// via `Schema::fields().find(...)` without allocating errors. Partial field-ID
/// coverage or unmapped summary columns conservatively fall back to full
/// on-disk `size_bytes`.
///
/// Used by [`OracleTableProvider::persisted_input`] on `PrePrunedPlan` memo
/// misses (for example when an above-scan filter prevents memoizing
/// `PrePrunedPlan`) so `RangeCache` write admission still compares projected
/// column working-set bytes against `cache.limit_bytes()` instead of summing
/// all on-disk columns.
#[must_use]
fn projected_compressed_bytes(
    files: &[HotFileSource],
    footers: &[Option<Arc<super::vortex_scan::CachedOpenedVortexFile>>],
    required_schema: &Schema,
) -> u64 {
    use crate::tables::fields::PARQUET_FIELD_ID;

    /// Strategy for mapping `required_schema` columns to each file's original
    /// footer summary column names.
    enum ProjectionMatch<'a> {
        /// No columns are projected (e.g. `SELECT COUNT(*)`).
        Empty,
        /// Every projected field carries `PARQUET:field_id`.
        ByFieldId(std::collections::HashSet<&'a str>),
        /// No projected field carries `PARQUET:field_id`; match by exact name.
        ByName,
        /// Mixed field-ID presence makes rename-safe resolution uncertain.
        Uncertain,
    }

    let strategy = if required_schema.fields().is_empty() {
        ProjectionMatch::Empty
    } else {
        let mut ids = std::collections::HashSet::with_capacity(required_schema.fields().len());
        let mut missing_id = false;
        for field in required_schema.fields() {
            if let Some(id) = field.metadata().get(PARQUET_FIELD_ID) {
                ids.insert(id.as_str());
            } else {
                missing_id = true;
            }
        }
        if ids.is_empty() {
            ProjectionMatch::ByName
        } else if missing_id {
            ProjectionMatch::Uncertain
        } else {
            ProjectionMatch::ByFieldId(ids)
        }
    };

    files
        .iter()
        .enumerate()
        .map(|(idx, file)| {
            let on_disk = u64::try_from(file.size_bytes).unwrap_or(u64::MAX);
            let Some(cached) = footers.get(idx).and_then(Option::as_ref) else {
                return on_disk;
            };
            match &strategy {
                ProjectionMatch::Empty => {
                    cached
                        .sizing_summary()
                        .compressed_bytes(false, on_disk, |_| false)
                }
                ProjectionMatch::ByName => {
                    cached
                        .sizing_summary()
                        .compressed_bytes(false, on_disk, |name| {
                            required_schema.fields().find(name).is_some()
                        })
                }
                ProjectionMatch::Uncertain => on_disk,
                ProjectionMatch::ByFieldId(required_ids) => {
                    let storage_schema = cached.storage_schema();
                    let storage_has_all_ids = !storage_schema.fields().is_empty()
                        && storage_schema
                            .fields()
                            .iter()
                            .all(|field| field.metadata().contains_key(PARQUET_FIELD_ID));
                    if !storage_has_all_ids {
                        return on_disk;
                    }
                    let uncertain = std::cell::Cell::new(false);
                    let bytes = cached
                        .sizing_summary()
                        .compressed_bytes(false, on_disk, |name| {
                            let Some((_, field)) = storage_schema.fields().find(name) else {
                                uncertain.set(true);
                                return false;
                            };
                            let Some(id) = field.metadata().get(PARQUET_FIELD_ID) else {
                                uncertain.set(true);
                                return false;
                            };
                            required_ids.contains(id.as_str())
                        });
                    if uncertain.get() { on_disk } else { bytes }
                }
            }
        })
        .fold(0_u64, u64::saturating_add)
}

/// Extracts a minimal Arrow [`Schema`] containing the distinct fields
/// referenced by `filters`, resolving each referenced column name against
/// `required_schema` first and falling back to `physical_schema`.
///
/// Returns `None` when `filters` is empty, references no columns (for example
/// a constant predicate), or references a column absent from both schemas.
#[must_use]
fn filter_referenced_schema(
    filters: &[Expr],
    required_schema: &Schema,
    physical_schema: &Schema,
) -> Option<Schema> {
    if filters.is_empty() {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    let mut fields = Vec::new();
    for expr in filters {
        for col in expr.column_refs() {
            if !seen.insert(col.name.as_str()) {
                continue;
            }
            let field = required_schema
                .fields()
                .find(col.name.as_str())
                .or_else(|| physical_schema.fields().find(col.name.as_str()))
                .map(|(_, f)| Arc::clone(f))?;
            fields.push(field);
        }
    }
    if fields.is_empty() {
        None
    } else {
        Some(Schema::new(fields))
    }
}

/// Computes compressed segment bytes for the filter-referenced columns across
/// `files` when `filters` references at least one known column.
///
/// Aligns `files` (which may be a pruned subsequence of `planned_kept`) with
/// `planned_footers` so every surviving file uses its own cached footer.
#[must_use]
fn filter_column_compressed_bytes(
    files: &[HotFileSource],
    planned_kept: &[HotFileSource],
    planned_footers: &[Option<Arc<super::vortex_scan::CachedOpenedVortexFile>>],
    filters: &[Expr],
    required_schema: &Schema,
    physical_schema: &Schema,
) -> Option<u64> {
    let filter_schema = filter_referenced_schema(filters, required_schema, physical_schema)?;
    if files.len() == planned_kept.len() {
        return Some(projected_compressed_bytes(
            files,
            planned_footers,
            &filter_schema,
        ));
    }
    let mut aligned_footers = Vec::with_capacity(files.len());
    let mut cursor = 0usize;
    for file in files {
        let mut found = None;
        while cursor < planned_kept.len() {
            let candidate_idx = cursor;
            cursor += 1;
            if planned_kept[candidate_idx].location == file.location {
                found = planned_footers.get(candidate_idx).cloned().flatten();
                break;
            }
        }
        aligned_footers.push(found);
    }
    Some(projected_compressed_bytes(
        files,
        &aligned_footers,
        &filter_schema,
    ))
}

/// Returns whether `RangeCache` writes should be admitted for a scan over
/// `files` with optional memoized `compressed_bytes` from [`OracleTableProvider::scan_size`],
/// optional `filter_column_compressed_bytes` for pushed filter predicates, and
/// `cache_limit_bytes` as the admission ceiling.
///
/// On a memo miss (`compressed_bytes == None`), conservatively sums each
/// file's full on-disk `size_bytes` (an upper bound on projected compressed
/// segment bytes) so an unsized large scan never thrashes the cache.
#[must_use]
fn should_admit_cache_writes_for_scan(
    files: &[HotFileSource],
    compressed_bytes: Option<u64>,
    filter_column_compressed_bytes: Option<u64>,
    cache_limit_bytes: u64,
) -> bool {
    let estimated_compressed = compressed_bytes.unwrap_or_else(|| {
        files
            .iter()
            .map(|file| u64::try_from(file.size_bytes).unwrap_or(u64::MAX))
            .fold(0_u64, u64::saturating_add)
    });
    should_admit_range_cache_writes(
        estimated_compressed,
        filter_column_compressed_bytes,
        cache_limit_bytes,
    )
}

/// Strips table qualifiers from pushed filter expressions so memo keys match
/// between logical-plan sizing (`OracleScans::collect`, which sees qualified
/// columns) and physical planning (`TableProvider::scan`, which receives
/// unqualified columns).
fn normalize_filter_key(filters: &[Expr]) -> Vec<Expr> {
    filters
        .iter()
        .map(|expr| datafusion::logical_expr::expr_rewriter::unnormalize_col(expr.clone()))
        .collect()
}

/// Returns whether `scope_filters` carries the exact same deduplicated set of
/// normalized conjunction-split predicates as `pushed` (i.e. no extra
/// above-scan predicates contributed to file elimination).
///
/// `OracleScans::collect` concatenates `TableScan.filters` with the `Filter`
/// directly above it, so any `TableProviderFilterPushDown::Inexact` predicate
/// appears twice in `scope_filters` and once in `pushed`. Deduplicating both
/// sides ensures repeated inexact predicates still match while any distinct
/// above-scan predicate still returns `false`.
fn scope_filters_match_pushed(pushed: &[Expr], scope_filters: &[Expr]) -> bool {
    let normalize_conjuncts = |exprs: &[Expr]| -> Vec<Expr> {
        let mut out = Vec::new();
        for expr in exprs
            .iter()
            .flat_map(datafusion::logical_expr::utils::split_conjunction)
            .map(|expr| datafusion::logical_expr::expr_rewriter::unnormalize_col(expr.clone()))
        {
            if !out.contains(&expr) {
                out.push(expr);
            }
        }
        out
    };
    let pushed_set = normalize_conjuncts(pushed);
    let scope_set = normalize_conjuncts(scope_filters);
    pushed_set.len() == scope_set.len() && scope_set.iter().all(|expr| pushed_set.contains(expr))
}

/// Per-file pruning result from single-pass [`OracleTableProvider::scan_size`],
/// carried straight into [`OracleTableProvider::persisted_input`] so 0-row
/// files are dropped before `DataSourceExec` and `max_partitions` collapses to
/// surviving splits while preserving truthful pruning metrics and per-scan
/// `RangeCache` admission accounting.
#[derive(Clone)]
struct PrePrunedPlan {
    /// Files with at least one possibly matching row (or unread footer).
    surviving_files: Vec<HotFileSource>,
    /// Kept split count across `surviving_files`, capping `max_partitions`.
    kept_splits: usize,
    /// Files ruled out by file-level bounds or zone-map statistics during sizing.
    pruned_by_statistics: usize,
    /// Files ruled out by Bloom filters alone during sizing.
    pruned_by_bloom: usize,
    /// Persisted projected compressed segment bytes across `surviving_files`,
    /// used by [`OracleTableProvider::persisted_input`] to decide `RangeCache`
    /// write admission for this scan independently of other scans.
    compressed_bytes: u64,
}

/// One scan's files as planned for its pushed filters, shared by sizing and
/// the physical scan.
///
/// Each kept file's statistics are built and its footer looked up once per
/// query here rather than once per caller.
struct PlannedFiles {
    /// The files whose declared bounds leave them possibly matching the
    /// pushed filters; a footer is read only for these.
    kept: Vec<HotFileSource>,
    /// Files dropped by declared time-column bounds before footer loading.
    pre_dropped_bounds: usize,
    /// Each kept file opened and validated via the cross-query cache in `kept`
    /// order, `None` for one that could not be opened or validated.
    footers: Vec<Option<Arc<super::vortex_scan::CachedOpenedVortexFile>>>,
}

impl fmt::Debug for OracleTableProvider {
    /// Redacts audit and storage internals while retaining structural diagnostics.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OracleTableProvider")
            .field("table", &self.table)
            .field("hot_file_count", &self.hot_files.len())
            .finish_non_exhaustive()
    }
}

impl OracleTableProvider {
    /// Narrows already-validated in-memory batches to the scan's closure schema.
    ///
    /// Test fixtures use it to stand in for a live leaf. Live rows arrive at
    /// the complete physical schema.
    /// Shallow-projecting them by name before the memory source keeps every
    /// union leaf on one schema, which is what lets the serialized plan's
    /// `Column` indices be closure indices everywhere. An empty batch vector
    /// still yields a source declaring the closure, so an empty branch is
    /// schema-identical to a populated one.
    ///
    /// Rebuilding each batch against the pinned schema also normalizes field
    /// metadata, not only order. A catalog-derived closure carries Iceberg's
    /// `PARQUET:field_id` on every field while rows projected out of a Scribe
    /// memtable do not, and the attempt encoder compares a fragment's declared
    /// schema against each batch exactly — so a leaf that declared the closure
    /// but emitted metadata-free batches would fail the fragment on its first
    /// row rather than serve it.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` error when a batch is missing a closure column,
    /// a cast fails, or Arrow rejects the projected batch.
    #[cfg(test)]
    pub(super) fn projected_memory_source(
        batches: &[RecordBatch],
        schema: &SchemaRef,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        let projected = batches
            .iter()
            .map(|batch| project_batch(batch, Arc::clone(schema)))
            .collect::<DataFusionResult<Vec<_>>>()?;
        Ok(
            datafusion::datasource::memory::MemorySourceConfig::try_new_exec(
                std::slice::from_ref(&projected),
                Arc::clone(schema),
                None,
            )?,
        )
    }

    /// Builds one provider from an already pinned sealed cut and its discovered live routes.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` error when Iceberg cannot construct its static
    /// provider.
    pub(crate) async fn try_new(inputs: OracleTableInputs) -> DataFusionResult<Self> {
        let OracleTableInputs {
            table,
            cached_snapshot,
            objects,
            hot_files,
            context,
            table_name,
            live,
        } = inputs;
        let time_axis = TimeAxis::of_iceberg(table.metadata()).ok_or_else(|| {
            DataFusionError::Internal(format!(
                "table {table_name} has no time partition field in its partition spec"
            ))
        })?;
        let iceberg = IcebergStaticTableProvider::try_new_from_table(table)
            .await
            .map_err(|error| DataFusionError::External(Box::new(error)))?;
        let physical_schema = promote_utf8_to_view(&iceberg.schema());
        Ok(Self {
            iceberg,
            cached_snapshot,
            time_axis,
            hot_files,
            objects,
            physical_schema,
            context,
            table: table_name,
            live: live.map(std::sync::OnceLock::from).unwrap_or_default(),
            planned: std::sync::Mutex::new(Vec::new()),
            pruned: std::sync::Mutex::new(Vec::new()),
            cold_sizing: AtomicBool::new(false),
        })
    }
}

impl OracleTableProvider {
    /// Loads each of `files`' Vortex footer and metadata segments into the
    /// node's footer cache, where the scan's opener finds them, as
    /// `DataFusion`'s `ListingTable` loads Parquet footers per file per scan
    /// when it infers statistics; a file already cached costs one lookup.
    ///
    /// Fetches run `meta_fetch_concurrency` at a time, as `DataFusion`'s do.
    /// A failed fetch is left to the scan, which reports it with its
    /// stale-object marker; a node without a cache does nothing.
    ///
    /// Returns each file opened on its footer in `files` order, its segments
    /// read through the node's byte cache, `None` for one that was not read;
    /// every file is `None` on a node without a cache.
    async fn cache_footers(
        &self,
        files: &[HotFileSource],
        options: &ConfigOptions,
    ) -> Vec<Option<Arc<super::vortex_scan::CachedOpenedVortexFile>>> {
        let Some(cache) = self.objects.storage().metadata_cache() else {
            return vec![None; files.len()];
        };
        let store = self.objects.storage().objects();
        let tenant = self.context.data_tenant_id;
        let metadata_resources = self.objects.storage().metadata_resources();
        // Fast path: when every file is already warm in OpenedVortexFileCache,
        // return synchronously without allocating per-file futures or a
        // buffered stream.
        let mut results = Vec::with_capacity(files.len());
        let mut misses = Vec::new();
        for (idx, file) in files.iter().enumerate() {
            let Ok(path) = self.objects.relativize_str(&file.location) else {
                results.push(None);
                continue;
            };
            let size = u64::try_from(file.size_bytes).unwrap_or(u64::MAX);
            if let Some(hit) =
                super::vortex_scan::try_get_cached_vortex_file(cache, path, tenant, size)
            {
                results.push(Some(hit));
            } else {
                results.push(None);
                misses.push((idx, path.to_owned(), size));
            }
        }
        if misses.is_empty() {
            return results;
        }
        let fetches: Vec<_> = misses
            .into_iter()
            .map(|(idx, path, size)| async move {
                let opened = super::vortex_scan::open_cached_vortex_file(
                    store,
                    cache,
                    self.objects.storage().data_cache(),
                    metadata_resources,
                    tenant,
                    path,
                    size,
                )
                .await
                .ok();
                (idx, opened)
            })
            .collect();
        let fetched: Vec<_> = futures_util::stream::iter(fetches)
            .buffered(options.execution.meta_fetch_concurrency.get())
            .collect()
            .await;
        for (idx, opened) in fetched {
            results[idx] = opened;
        }
        results
    }

    /// Test convenience wrapper around [`Self::planned_files_with_key`] that
    /// normalizes `filters` on the fly with no pre-compiled sizer.
    ///
    /// # Errors
    ///
    /// Propagates any error from [`Self::planned_files_with_key`].
    #[cfg(test)]
    async fn planned_files(
        &self,
        state: &dyn Session,
        filters: &[Expr],
    ) -> DataFusionResult<Arc<PlannedFiles>> {
        let filter_key = normalize_filter_key(filters);
        self.planned_files_with_key(state, filters, &filter_key, None)
            .await
    }

    /// Plans the files one scan under the pushed `filters` reads, reusing
    /// the previous plan when it was made with the same pre-normalized
    /// `filter_key`.
    ///
    /// Lists the pinned snapshot's published files Iceberg keeps under
    /// `filters` and appends the hot files, keeps those [`Self::keep`] cannot
    /// rule out under `filters`, and loads the kept files' footers through
    /// [`Self::cache_footers`]. Accepts an optional pre-compiled
    /// `precomputed_sizer` (when the caller already built a
    /// [`crate::scan_sizing::ScanSizer`] for the exact `filters`) so hot
    /// filtered queries avoid duplicate filter normalization and
    /// `PruningPredicate` compilation. Sizing and the physical scan both call
    /// this, so one query lists, prunes, and looks its footers up once.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` error when Iceberg cannot list the snapshot's
    /// files or a listed file is refused (see [`published_files`]).
    async fn planned_files_with_key(
        &self,
        state: &dyn Session,
        filters: &[Expr],
        filter_key: &[Expr],
        precomputed_sizer: Option<&crate::scan_sizing::ScanSizer<'_>>,
    ) -> DataFusionResult<Arc<PlannedFiles>> {
        if let Ok(planned) = self.planned.lock()
            && let Some((_, files)) = planned
                .iter()
                .find(|(planned_filters, _)| planned_filters.as_slice() == filter_key)
        {
            return Ok(Arc::clone(files));
        }
        let mut files = if let Some(snapshot) = &self.cached_snapshot {
            cached_published_files(snapshot, &self.physical_schema, filters, precomputed_sizer)?
        } else {
            let published = self.iceberg.scan(state, None, filters, None).await?;
            let published = published
                .downcast_ref::<IcebergTableScan>()
                .ok_or_else(|| {
                    DataFusionError::Plan("Oracle requires the pinned IcebergTableScan".to_owned())
                })?;
            published_files(published, state.config().target_partitions()).await?
        };
        files.extend(self.hot_files.iter().cloned());
        let has_bounded_time = !filters.is_empty()
            && files.iter().any(|file| {
                matches!(
                    file.event_time,
                    crate::catalog::event_time::EventTimeStatistics::Bounded { .. }
                )
            });
        let (kept, pre_dropped_bounds) = if has_bounded_time {
            let total = files.len();
            let keep = if let Some(sizer) = precomputed_sizer {
                self.keep(&files, sizer)
            } else {
                let pushed = crate::scan_sizing::ScanScope {
                    columns: Vec::new(),
                    filters: filters.to_vec(),
                };
                self.keep(
                    &files,
                    &crate::scan_sizing::ScanSizer::new(&pushed, &self.physical_schema),
                )
            };
            let kept: Vec<HotFileSource> = files
                .into_iter()
                .zip(keep)
                .filter(|(_, keep)| *keep)
                .map(|(file, _)| file)
                .collect();
            let dropped = total.saturating_sub(kept.len());
            (kept, dropped)
        } else {
            (files, 0)
        };
        let footers = self.cache_footers(&kept, state.config().options()).await;
        let planned = Arc::new(PlannedFiles {
            kept,
            pre_dropped_bounds,
            footers,
        });
        if let Ok(mut memo) = self.planned.lock() {
            insert_bounded_memo(&mut memo, filter_key.to_vec(), Arc::clone(&planned));
        }
        Ok(planned)
    }

    /// Returns the canonical name of the table this provider reads.
    pub(super) fn table(&self) -> &str {
        &self.table
    }

    /// Sets the live routes discovery found for this table; a second call
    /// keeps the first routes.
    pub(super) fn set_live(&self, routes: super::live::LiveTableRoutes) {
        let _ = self.live.set(routes);
    }

    /// Returns `true` when [`Self::scan_size`] encountered any candidate file
    /// whose footer or pruning metadata segment was not yet cached.
    pub(super) fn had_cold_sizing(&self) -> bool {
        self.cold_sizing.load(Ordering::Acquire)
    }

    /// Estimates what one scan of this table reads, before its physical plan
    /// exists: the bytes, and the row groups of its Parquet files.
    ///
    /// The files are those [`Self::planned_files_with_key`] keeps under `pushed`, the
    /// same files [`Self::persisted_input`] scans, less those [`Self::keep`]
    /// rules out under the scope's filters, which may add conjuncts evaluated
    /// above the scan. Each remaining file is sized by
    /// [`crate::scan_sizing::ScanSizer::file_size`] from the footer planning
    /// already loaded, and the live routes count the bytes Scribe reported
    /// for the same scope; live data has no row groups.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` error when Iceberg cannot list the snapshot's
    /// files or a listed file is refused (see [`published_files`]).
    pub(super) async fn scan_size(
        &self,
        state: &dyn Session,
        pushed: &[Expr],
        scope: &crate::scan_sizing::ScanScope,
    ) -> DataFusionResult<crate::scan_sizing::ScanSize> {
        let sizer = crate::scan_sizing::ScanSizer::new(scope, &self.physical_schema);
        let filter_key = normalize_filter_key(pushed);
        let matches_pushed = scope_filters_match_pushed(pushed, &scope.filters);
        let planned = self
            .planned_files_with_key(state, pushed, &filter_key, matches_pushed.then_some(&sizer))
            .await?;
        let pre_dropped_bounds = planned.pre_dropped_bounds;
        let scope_keep = self.keep(&planned.kept, &sizer);
        let mut scope_dropped_bounds = 0_usize;
        let mut candidates = Vec::with_capacity(planned.kept.len());
        for ((file, footer), keep) in planned.kept.iter().zip(&planned.footers).zip(scope_keep) {
            if keep {
                candidates.push((file, footer));
            } else {
                scope_dropped_bounds += 1;
            }
        }
        let vortex_filter = if !candidates.is_empty() && sizer.has_pruning() {
            sizer.vortex_filter_with_converter(
                super::vortex_scan::oracle_expression_converter().as_ref(),
            )
        } else {
            None
        };
        let filter_columns = if vortex_filter.is_some() {
            sizer.filter_columns()
        } else {
            Vec::new()
        };
        let mut results: Vec<(&HotFileSource, crate::scan_sizing::VortexFileSizing)> =
            Vec::with_capacity(candidates.len());
        let mut async_candidates: Vec<(
            usize,
            &HotFileSource,
            &Arc<super::vortex_scan::CachedOpenedVortexFile>,
        )> = Vec::new();
        for (file, footer) in &candidates {
            let on_disk = u64::try_from(file.size_bytes).unwrap_or(u64::MAX);
            match (footer.as_ref(), vortex_filter.as_ref()) {
                (Some(cached), Some(filter))
                    if cached.sizing_summary().needs_split_pruning(&filter_columns) =>
                {
                    let slot = results.len();
                    results.push((*file, crate::scan_sizing::VortexFileSizing::default()));
                    async_candidates.push((slot, *file, cached));
                    let _ = filter;
                }
                (Some(cached), filter) => {
                    let sizing = sizer.size_vortex_file_with_summary_sync(
                        Some(cached.file()),
                        Some(cached.sizing_summary()),
                        filter,
                        on_disk,
                    );
                    results.push((*file, sizing));
                }
                (None, _) => {
                    let sizing =
                        sizer.size_vortex_file_with_summary_sync(None, None, None, on_disk);
                    results.push((*file, sizing));
                }
            }
        }
        if let Some(filter) = vortex_filter.as_ref()
            && !async_candidates.is_empty()
        {
            if let [(slot, file, cached)] = async_candidates.as_slice() {
                let on_disk = u64::try_from(file.size_bytes).unwrap_or(u64::MAX);
                let sizing = sizer
                    .size_vortex_file_with_summary(
                        cached.file(),
                        cached.sizing_summary(),
                        filter,
                        on_disk,
                    )
                    .await;
                results[*slot].1 = sizing;
            } else {
                let futs: Vec<_> = async_candidates
                    .into_iter()
                    .map(|(slot, file, cached)| {
                        let on_disk = u64::try_from(file.size_bytes).unwrap_or(u64::MAX);
                        let sizer = &sizer;
                        async move {
                            let sizing = sizer
                                .size_vortex_file_with_summary(
                                    cached.file(),
                                    cached.sizing_summary(),
                                    filter,
                                    on_disk,
                                )
                                .await;
                            (slot, sizing)
                        }
                    })
                    .collect();
                let async_results: Vec<_> = futures_util::stream::iter(futs)
                    .buffered(
                        state
                            .config()
                            .options()
                            .execution
                            .meta_fetch_concurrency
                            .get(),
                    )
                    .collect()
                    .await;
                for (slot, sizing) in async_results {
                    results[slot].1 = sizing;
                }
            }
        }

        let mut persisted = crate::scan_sizing::ScanSize::default();
        let mut persisted_compressed = 0_u64;
        let mut surviving_files = Vec::with_capacity(results.len());
        let mut kept_splits = 0_usize;
        let mut pruned_by_statistics = pre_dropped_bounds.saturating_add(scope_dropped_bounds);
        let mut pruned_by_bloom = 0_usize;
        let mut had_cold_fallback = false;
        for (file, sizing) in results {
            had_cold_fallback |= sizing.fell_back;
            persisted = persisted.plus(sizing.size);
            persisted_compressed = persisted_compressed.saturating_add(sizing.compressed_bytes);
            if sizing.keep {
                surviving_files.push(file.clone());
                let file_splits = usize::try_from(sizing.size.row_groups)
                    .unwrap_or(usize::MAX)
                    .max(1);
                kept_splits = kept_splits.saturating_add(file_splits);
            } else {
                match sizing.pruned_by {
                    Some(crate::scan_sizing::FilePrunedBy::Bloom) => {
                        pruned_by_bloom += 1;
                    }
                    Some(crate::scan_sizing::FilePrunedBy::Statistics) | None => {
                        pruned_by_statistics += 1;
                    }
                }
            }
        }
        if had_cold_fallback {
            self.cold_sizing.store(true, Ordering::Release);
        }
        if matches_pushed {
            let plan = PrePrunedPlan {
                surviving_files,
                kept_splits,
                pruned_by_statistics,
                pruned_by_bloom,
                compressed_bytes: persisted_compressed,
            };
            if let Ok(mut guard) = self.pruned.lock() {
                insert_bounded_memo(&mut guard, filter_key, plan);
            }
        }
        let live = self.live.get().map_or(0, |live| {
            live.routes
                .iter()
                .map(|route| route.bytes)
                .fold(0_u64, u64::saturating_add)
        });
        Ok(persisted.plus(crate::scan_sizing::ScanSize {
            bytes: live,
            row_groups: 0,
        }))
    }

    /// Returns, in `files` order, whether each file's declared bounds leave
    /// it possibly matching `sizer`'s filters, by
    /// [`crate::scan_sizing::ScanSizer::keep`].
    ///
    /// These are the bounds the scan's file pruner excludes a file by before
    /// its footer is opened, so a footer is fetched only for a file the scan
    /// may read.
    fn keep(
        &self,
        files: &[HotFileSource],
        sizer: &crate::scan_sizing::ScanSizer<'_>,
    ) -> Vec<bool> {
        let time_column = self.time_axis.column();
        if !sizer.prunes_column(time_column)
            || !files.iter().any(|file| {
                matches!(
                    file.event_time,
                    crate::catalog::event_time::EventTimeStatistics::Bounded { .. }
                )
            })
        {
            return vec![true; files.len()];
        }
        let unknown = Arc::new(Statistics::new_unknown(&self.physical_schema));
        let statistics: Vec<_> = files
            .iter()
            .map(|file| {
                file.statistics(&self.physical_schema, Some(time_column))
                    .map_or_else(|| Arc::clone(&unknown), Arc::new)
            })
            .collect();
        sizer.keep(&statistics, files.len())
    }

    /// Builds this cut's persisted leaf: one Vortex scan over
    /// the published Iceberg objects and the unpublished hot files, as a
    /// listing table plans one `DataSourceExec` over all of its files.
    ///
    /// The scan carries no predicate of its own; `DataFusion`'s filter
    /// pushdown places the query's predicate in it.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` error when Iceberg cannot list the snapshot's
    /// files, a listed file is refused (see [`published_files`]), or the scan
    /// cannot be built.
    async fn persisted_input(
        &self,
        state: &dyn Session,
        required_schema: &SchemaRef,
        filters: &[Expr],
        has_live_routes: bool,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        let options = state.config().options();
        let filter_key = normalize_filter_key(filters);
        let planned = self
            .planned_files_with_key(state, filters, &filter_key, None)
            .await?;
        let pre_pruned = self.pruned.lock().ok().and_then(|guard| {
            guard
                .iter()
                .find(|(pruned_filters, _)| *pruned_filters == filter_key)
                .map(|(_, plan)| plan.clone())
        });
        let objects = HotObjects::Warehouse(Arc::clone(&self.objects));
        let (files, max_partitions, pruned_stats, pruned_bloom, compressed_bytes) = match pre_pruned
        {
            Some(pruned) => (
                pruned.surviving_files,
                Some(pruned.kept_splits.max(1)),
                pruned.pruned_by_statistics,
                pruned.pruned_by_bloom,
                Some(pruned.compressed_bytes),
            ),
            None => (
                planned.kept.clone(),
                None,
                planned.pre_dropped_bounds,
                0,
                None,
            ),
        };
        let cache_writes = self.objects.storage().data_cache().is_none_or(|cache| {
            let compressed_bytes = compressed_bytes.or_else(|| {
                Some(projected_compressed_bytes(
                    &files,
                    &planned.footers,
                    required_schema,
                ))
            });
            let filter_bytes = if should_admit_cache_writes_for_scan(
                &files,
                compressed_bytes,
                None,
                cache.limit_bytes(),
            ) {
                None
            } else {
                filter_column_compressed_bytes(
                    &files,
                    &planned.kept,
                    &planned.footers,
                    filters,
                    required_schema,
                    &self.physical_schema,
                )
            };
            should_admit_cache_writes_for_scan(
                &files,
                compressed_bytes,
                filter_bytes,
                cache.limit_bytes(),
            )
        });
        let allow_exact = matches!(objects, HotObjects::Warehouse(_))
            && self.hot_files.is_empty()
            && !has_live_routes
            && filters.is_empty()
            && pruned_stats == 0
            && pruned_bloom == 0
            && self
                .cached_snapshot
                .as_ref()
                .is_none_or(|snapshot| !snapshot.has_deletes);
        let exact_statistics = if allow_exact
            && files.len() == planned.footers.len()
            && planned.footers.iter().all(Option::is_some)
        {
            let validated: Vec<_> = planned
                .footers
                .iter()
                .filter_map(|entry| {
                    entry
                        .as_ref()
                        .map(|cached| (cached.file().footer(), cached.storage_schema().as_ref()))
                })
                .collect();
            crate::vortex::evidence::exact_vortex_statistics(required_schema, &validated)
        } else {
            None
        };
        let effective_partitions = max_partitions
            .map_or(options.execution.target_partitions, |cap| {
                cap.min(options.execution.target_partitions)
            })
            .max(1);
        let scan_concurrency = vortex_scan_concurrency(
            &files,
            effective_partitions,
            options.optimizer.repartition_file_min_size,
        );
        let source = super::vortex_scan::vortex_source_with_options(
            &objects,
            self.context.data_tenant_id,
            required_schema,
            cache_writes,
            Some(scan_concurrency),
        );
        // Preserve truthful pruning metrics for files dropped before DataSourceExec.
        if pruned_stats > 0 || pruned_bloom > 0 {
            let stats_pm = datafusion::physical_plan::metrics::PruningMetrics::new();
            if pruned_stats > 0 {
                stats_pm.add_pruned(pruned_stats);
            }
            if pruned_bloom > 0 {
                stats_pm.add_matched(pruned_bloom);
            }
            MetricBuilder::new(source.metrics()).build(MetricValue::PruningMetrics {
                name: "row_groups_pruned_statistics".into(),
                pruning_metrics: stats_pm,
            });
        }
        if pruned_bloom > 0 {
            let bloom_pm = datafusion::physical_plan::metrics::PruningMetrics::new();
            bloom_pm.add_pruned(pruned_bloom);
            MetricBuilder::new(source.metrics()).build(MetricValue::PruningMetrics {
                name: "row_groups_pruned_bloom_filter".into(),
                pruning_metrics: bloom_pm,
            });
        }
        hot_file_scan_with_statistics(
            source,
            files,
            &objects,
            required_schema,
            Some(self.time_axis.column()),
            options,
            (
                max_partitions,
                exact_statistics,
                self.cached_snapshot.as_deref(),
                Some(self.context.data_tenant_id),
            ),
        )
    }
}

#[async_trait]
impl TableProvider for OracleTableProvider {
    /// Returns the table's complete physical schema, which is also the
    /// caller-visible schema.
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.physical_schema)
    }

    /// Oracle tables are durable base tables.
    fn table_type(&self) -> TableType {
        TableType::Base
    }

    /// Reports pushdown exactly as the pinned Iceberg provider does, so the
    /// filters Iceberg can plan with reach its manifest pruning.
    ///
    /// # Errors
    ///
    /// Returns the Iceberg provider's error.
    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> DataFusionResult<Vec<TableProviderFilterPushDown>> {
        self.iceberg.supports_filters_pushdown(filters)
    }

    /// Builds the exact `Iceberg + hot + live` disjoint source.
    ///
    /// Planning reads Iceberg manifests to list the snapshot's files and loads
    /// the kept published files' footers into the node's footer cache; row
    /// bytes are first read only when `DataFusion` executes the already
    /// audited plan.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` planning error when a source or projection cannot
    /// be represented with the pinned physical schema.
    async fn scan(
        &self,
        state: &dyn Session,
        projection: Option<&[usize]>,
        filters: &[Expr],
        _limit: Option<usize>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        // One closure, derived once, governs every leaf below and every
        // operator above. Nothing downstream recomputes a column set or order.
        let scan_projection = OracleScanProjection::try_new(
            &self.physical_schema,
            self.time_axis.column(),
            projection,
        )?;
        let required_schema = Arc::clone(&scan_projection.required_schema);
        let has_live_routes = self.live.get().is_some_and(|live| !live.routes.is_empty());
        let mut inputs = vec![
            self.persisted_input(state, &required_schema, filters, has_live_routes)
                .await?,
        ];
        // One live leaf over the discovered routes. It captures routes and the
        // closure only; fragments open at execution, after admission and the
        // audited read decision.
        if let Some(live) = self.live.get()
            && !live.routes.is_empty()
        {
            inputs.push(Arc::new(super::live::LiveScribeExec::new(
                live.clone(),
                self.time_axis.clone(),
                super::assignment_schema_fingerprint(&self.physical_schema),
                scan_projection.required_columns.clone(),
                Arc::clone(&required_schema),
                state.config().target_partitions(),
            )));
        }
        let union = UnionExec::try_new(inputs)?;
        // Resolved by name against the union's actual output, which is the
        // closure — never against the full-schema ordinals the caller
        // supplied.
        project_plan_by_name(union, &scan_projection.output_names)
    }
}

/// Resolves `DataFusion`'s requested scan output to public column names.
///
/// A repeated requested ordinal stays repeated: the caller's output shape is
/// the caller's business, and only the leaf closure derived from these names is
/// deduplicated. A `None` projection means every table column; it never means
/// zero columns.
///
/// # Errors
///
/// Returns a `DataFusion` plan error when a requested ordinal falls outside the
/// table schema, which is a planner contract failure rather than a column the
/// scan may quietly drop.
fn scan_output_names(
    schema: &Schema,
    projection: Option<&[usize]>,
) -> DataFusionResult<Vec<String>> {
    let Some(projection) = projection else {
        return Ok(schema
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect());
    };
    projection
        .iter()
        .map(|index| {
            schema
                .fields()
                .get(*index)
                .map(|field| field.name().clone())
                .ok_or_else(|| {
                    DataFusionError::Plan("table projection ordinal is out of range".to_owned())
                })
        })
        .collect()
}

/// Computes the canonical `required_columns` closure: the requested scan output
/// names, stably deduplicated.
///
/// A closure is never empty. A request that reads no column, such as
/// `COUNT(*)`, still needs every leaf to report row counts, so it reads the
/// table's always-present non-null time column instead of producing
/// zero-column batches across Iceberg, Parquet, IPC, and distributed frames.
fn required_columns_closure(output_names: &[String], time_column: &str) -> Vec<String> {
    let mut required = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for name in output_names.iter().cloned() {
        if seen.insert(name.clone()) {
            required.push(name);
        }
    }
    if required.is_empty() {
        required.push(time_column.to_owned());
    }
    required
}

/// Selects `names` out of one complete physical schema, by name, in order.
///
/// Returns the narrowed schema — complete `Field` values and the complete
/// schema's own metadata preserved — together with each name's index in the
/// complete schema. The leader's scan planning and every follower resolver
/// derive their leaf schema through this one function, so a signed closure
/// means exactly one Arrow schema everywhere it is validated.
///
/// # Errors
///
/// Returns a `DataFusion` plan error when `schema` contains duplicate field
/// names, which makes name-based selection ambiguous, or when a requested name
/// is absent from it. Neither is silently repaired: a follower that quietly
/// deduplicated or reordered a signed assignment would read something other
/// than what the leader signed.
pub(super) fn select_schema_by_name(
    schema: &Schema,
    names: &[String],
) -> DataFusionResult<(SchemaRef, Vec<usize>)> {
    let mut indices = Vec::with_capacity(names.len());
    let mut fields = Vec::with_capacity(names.len());
    for name in names {
        let matches = schema
            .fields()
            .iter()
            .enumerate()
            .filter(|(_, field)| field.name() == name)
            .collect::<Vec<_>>();
        let [(index, field)] = matches.as_slice() else {
            return Err(DataFusionError::Plan(if matches.is_empty() {
                format!("physical schema is missing required column `{name}`")
            } else {
                format!("physical schema names column `{name}` more than once")
            }));
        };
        indices.push(*index);
        fields.push(Arc::clone(field));
    }
    Ok((
        Arc::new(Schema::new_with_metadata(
            arrow::datatypes::Fields::from(fields),
            schema.metadata().clone(),
        )),
        indices,
    ))
}

/// One leader-owned physical projection closure shared by every scan leaf.
///
/// [`OracleTableProvider::scan`] builds this once from the complete physical
/// schema and the caller's request, then hands the same value to every union
/// leaf, the remote placeholders, the provider-local filter, and the final
/// output projection. No leaf recomputes its own column
/// set or order: a follower revalidates the signed closure against the schema
/// its own catalog resolves, so two components deriving the same set in a
/// different order would refuse each other's assignments.
#[derive(Debug)]
struct OracleScanProjection {
    /// Column names this scan outputs, in requested order, with a repeated
    /// requested ordinal preserved.
    output_names: Vec<String>,
    /// Stable-deduplicated, never-empty leaf closure of the outputs.
    required_columns: Vec<String>,
    /// Complete-schema fields selected by `required_columns`, in that order.
    required_schema: SchemaRef,
}

impl OracleScanProjection {
    /// Derives the closure for one scan request.
    ///
    /// # Errors
    ///
    /// Returns a `DataFusion` plan error when a requested ordinal is out of
    /// range, when the complete physical schema is ambiguous, or when a closure
    /// name is absent from it.
    fn try_new(
        physical_schema: &Schema,
        time_column: &str,
        projection: Option<&[usize]>,
    ) -> DataFusionResult<Self> {
        let output_names = scan_output_names(physical_schema, projection)?;
        let required_columns = required_columns_closure(&output_names, time_column);
        let (required_schema, _) = select_schema_by_name(physical_schema, &required_columns)?;
        Ok(Self {
            output_names,
            required_columns,
            required_schema,
        })
    }
}

/// Returns `plan`, or a name-resolved projection of it, exposing exactly
/// `names` in that order.
///
/// Used at every boundary where a dependency may return the right columns in
/// its own order: the closure is authoritative, so the plan is adapted to it
/// rather than the closure being rewritten to match a source. A plan that
/// already matches is returned untouched, which keeps an unprojected scan free
/// of a no-op operator.
///
/// # Errors
///
/// Returns a `DataFusion` plan error when a name does not resolve against the
/// plan's own output schema, or when `DataFusion` rejects the projection.
pub(super) fn project_plan_by_name(
    plan: Arc<dyn ExecutionPlan>,
    names: &[String],
) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
    let schema = plan.schema();
    if schema.fields().len() == names.len()
        && schema
            .fields()
            .iter()
            .zip(names)
            .all(|(field, name)| field.name() == name)
    {
        return Ok(plan);
    }
    let expressions = names
        .iter()
        .map(|name| {
            let column = Column::new_with_schema(name, &schema)?;
            Ok((
                Arc::new(column) as Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                name.clone(),
            ))
        })
        .collect::<DataFusionResult<Vec<_>>>()?;
    Ok(Arc::new(ProjectionExec::try_new(expressions, plan)?))
}

/// Projects one physical batch to the pinned schema by field name.
///
/// Each field is first matched at its own position and found by name only
/// when that position holds a different field, so a batch already in the
/// pinned order costs no per-field schema scan.
///
/// The row count is carried explicitly rather than inferred from the columns,
/// because a projected schema is legitimately allowed to be empty: an output
/// projection for `count(*)` has zero columns and a real row count. Arrow
/// cannot recover that count from the columns, so dropping it would turn a
/// valid narrow scan into an execution failure.
///
/// # Errors
///
/// Returns a `DataFusion` error when a required field is missing, a cast fails,
/// or Arrow rejects the projected batch.
/// Promotes top-level `DataType::Utf8` columns to `DataType::Utf8View` so
/// scans, `FilterExec`, `AggregateExec`, and `SortExec` operate on
/// inline-prefix string views without copying `StringArray` buffers.
///
/// [`super::query_stream::QueryIpcEncoder`] demotes `Utf8View` back to `Utf8`
/// at the wire boundary so external callers continue to observe `Utf8`.
pub(crate) fn promote_utf8_to_view(schema: &SchemaRef) -> SchemaRef {
    use arrow::datatypes::{DataType, Field};
    if !schema
        .fields()
        .iter()
        .any(|field| matches!(field.data_type(), DataType::Utf8))
    {
        return Arc::clone(schema);
    }
    let fields: Vec<Field> = schema
        .fields()
        .iter()
        .map(|field| {
            if matches!(field.data_type(), DataType::Utf8) {
                Field::new(field.name(), DataType::Utf8View, field.is_nullable())
                    .with_metadata(field.metadata().clone())
            } else {
                field.as_ref().clone()
            }
        })
        .collect();
    Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone()))
}

/// Projects and casts a hot/memtable batch into the target closure schema.
pub(super) fn project_batch(
    batch: &RecordBatch,
    schema: SchemaRef,
) -> DataFusionResult<RecordBatch> {
    let source = batch.schema_ref().fields();
    let columns = schema
        .fields()
        .iter()
        .enumerate()
        .map(|(position, field)| {
            // Hot batches normally arrive already projected in the target
            // order, so the same position is checked before a name scan.
            let index = match source.get(position) {
                Some(candidate) if candidate.name() == field.name() => position,
                _ => batch.schema_ref().index_of(field.name()).map_err(|_| {
                    DataFusionError::Execution(format!(
                        "hot file is missing required field `{}`",
                        field.name()
                    ))
                })?,
            };
            let column = batch.column(index);
            if column.data_type() == field.data_type() {
                Ok(Arc::clone(column))
            } else {
                cast(column, field.data_type()).map_err(DataFusionError::from)
            }
        })
        .collect::<DataFusionResult<Vec<_>>>()?;
    RecordBatch::try_new_with_options(
        schema,
        columns,
        &arrow::record_batch::RecordBatchOptions::new().with_row_count(Some(batch.num_rows())),
    )
    .map_err(DataFusionError::from)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::oracle::bindings::{OracleExecutionBindingInputs, OracleExecutionBindings};
    use crate::oracle::nested_pushdown::FileReadPlan;
    use arrow::array::{
        ArrayRef, FixedSizeBinaryArray, Int64Array, StringArray, TimestampMicrosecondArray,
    };
    use arrow::datatypes::{DataType, TimeUnit};
    use bytes::Bytes;
    use datafusion::common::tree_node::TreeNode;
    use datafusion::datasource::memory::MemorySourceConfig;
    use datafusion::execution::TaskContext;
    use datafusion::logical_expr::{col, lit};
    use datafusion::physical_expr::PhysicalExpr;
    use datafusion::physical_plan::union::UnionExec;
    use futures_util::StreamExt;
    use parquet::arrow::arrow_reader::ArrowReaderMetadata;
    use parquet::file::properties::WriterProperties;
    use std::collections::HashMap;
    use wyrd_runtime::Principal;
    use wyrd_runtime::permission::PermissionSet;
    use wyrd_spec::DataTenantId;
    use wyrd_spec::auth::PrincipalId;
    use wyrd_spec::request_id::RequestId;
    use wyrd_spec::vala::api::AuthMethod;

    use crate::oracle::live::LiveTableRoutes;
    use crate::storage::file_cache::{
        GranuleStats, ObjectIdentity, PreparedColumnStats, PreparedFileIndex, PreparedIndexKey,
        StatScalar,
    };
    use datafusion::datasource::physical_plan::ParquetSource;

    /// Event-time statistics for a fixture whose pruning decision is not the
    /// behavior under test.
    ///
    /// Unusable is the fail-open value, so a fixture built with it is retained
    /// by every query interval and cannot accidentally disappear from a test
    /// that is measuring something else.
    fn unusable_event_time() -> crate::catalog::event_time::EventTimeStatistics {
        crate::catalog::event_time::EventTimeStatistics::Unusable(
            crate::catalog::event_time::EventTimeBoundsDefect::Missing,
        )
    }

    /// Builds a warehouse store over a fresh temporary root, composed the way
    /// an Oracle-serving node composes it.
    ///
    /// # Panics
    /// Panics when the temporary root cannot be created.
    pub(in crate::oracle) fn fixture_objects() -> Arc<BifrostIcebergStorage> {
        warehouse_objects(&tempfile::tempdir().expect("fixture storage root").keep())
    }

    /// Builds the warehouse store rooted at `root`, with the node footer cache.
    pub(in crate::oracle) fn warehouse_objects(
        root: &std::path::Path,
    ) -> Arc<BifrostIcebergStorage> {
        Arc::new(BifrostIcebergStorage::new(
            crate::storage::BifrostStorage::for_test(root, true),
            &format!("file://{}", root.display()),
        ))
    }

    /// The one tenant every fixture object is written for and read as.
    pub(in crate::oracle) static FIXTURE_TENANT: std::sync::LazyLock<DataTenantId> =
        std::sync::LazyLock::new(DataTenantId::new_v7);

    /// The time column every Oracle fixture table declares.
    pub(in crate::oracle) const FIXTURE_TIME_COLUMN: &str = "event_time";

    /// Builds the production writer recipe with a footer proving
    /// [`FIXTURE_TENANT`], the way every Bifrost producer writes.
    pub(in crate::oracle) fn fixture_writer_properties(
        bloom_columns: &[String],
    ) -> WriterProperties {
        crate::parquet::writer_properties::bifrost_writer_properties_with_metadata(
            vec![crate::parquet::footer::tenant_key_value(*FIXTURE_TENANT)],
            FIXTURE_TIME_COLUMN,
            bloom_columns,
        )
    }

    /// In-memory sources remain unavailable while scan accumulators aggregate
    /// actual bytes.
    #[test]
    fn scan_stats_preserve_non_file_absence_and_scan_aggregation() {
        let batch = RecordBatch::new_empty(Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )])));
        let source = MemorySourceConfig::try_new_exec(
            std::slice::from_ref(&vec![batch]),
            Arc::new(Schema::new(vec![Field::new(
                "value",
                DataType::Int64,
                false,
            )])),
            None,
        )
        .expect("memory source is valid");
        let mut memory_only = OracleQueryScanStats::from_plan(source.as_ref());
        memory_only.finalize();
        assert_eq!(memory_only.physical_bytes_scanned, None);

        let scans = Arc::new(RemoteScanMetrics::default());
        for bytes in [11, 7] {
            scans.record_footer(WorkerScanStats {
                bytes_scanned: Some(bytes),
                files_scanned: 1,
                ..WorkerScanStats::default()
            });
        }
        let mut stats = OracleQueryScanStats {
            remote_handles: vec![scans],
            ..OracleQueryScanStats::default()
        };
        stats.finalize();
        assert_eq!(stats.physical_bytes_scanned, Some(18));
        assert_eq!(stats.files_scanned, 2);
    }

    /// Local file scans' output rows sum across partitions and scans, and
    /// are unavailable when no scan reported them or a remote scan also ran.
    ///
    /// # Panics
    ///
    /// Panics when a summed or unavailable row count is wrong.
    #[test]
    fn scan_stats_sum_local_output_rows() {
        use datafusion::physical_plan::metrics::{ExecutionPlanMetricsSet, MetricBuilder};
        let scan = |rows: &[usize]| {
            let set = ExecutionPlanMetricsSet::new();
            for (partition, rows) in rows.iter().enumerate() {
                MetricBuilder::new(&set).output_rows(partition).add(*rows);
            }
            set
        };
        let mut stats = OracleQueryScanStats {
            physical_metrics: vec![scan(&[3, 4]), scan(&[5])],
            ..OracleQueryScanStats::default()
        };
        stats.finalize();
        assert_eq!(stats.physical_rows_scanned, Some(12));

        let mut unreported = OracleQueryScanStats {
            physical_metrics: vec![ExecutionPlanMetricsSet::new()],
            ..OracleQueryScanStats::default()
        };
        unreported.finalize();
        assert_eq!(unreported.physical_rows_scanned, None);

        let mut mixed = OracleQueryScanStats {
            physical_metrics: vec![scan(&[3])],
            remote_handles: vec![Arc::new(RemoteScanMetrics::default())],
            ..OracleQueryScanStats::default()
        };
        mixed.finalize();
        assert_eq!(mixed.physical_rows_scanned, None);
    }

    /// Terminal aggregation is monotonic and emits exactly once after a drop.
    #[test]
    fn scan_stats_terminal_collection_is_exactly_once() {
        let scans = Arc::new(RemoteScanMetrics::default());
        let footer = |bytes| WorkerScanStats {
            bytes_scanned: Some(bytes),
            files_scanned: 1,
            partitions_scanned: 1,
            ..WorkerScanStats::default()
        };
        scans.record_footer(footer(5));
        let mut stats = OracleQueryScanStats {
            remote_handles: vec![Arc::clone(&scans)],
            ..OracleQueryScanStats::default()
        };
        stats.finalize();
        scans.record_footer(footer(9));
        stats.finalize();
        assert_eq!(stats.physical_bytes_scanned, Some(5));
        assert_eq!(stats.files_scanned, 1);
        assert_eq!(stats.partitions_scanned, 1);
    }

    /// Files counted from the plan but skipped by a distributed task's
    /// `FilePruner` are not reported as scanned.
    #[test]
    fn scan_stats_exclude_files_distributed_tasks_pruned() {
        let scans = Arc::new(RemoteScanMetrics::default());
        scans.record_pruned_files(2);
        let mut stats = OracleQueryScanStats {
            files_scanned: 3,
            remote_handles: vec![scans],
            ..OracleQueryScanStats::default()
        };
        stats.finalize();
        assert_eq!(stats.files_scanned, 1);
        assert_eq!(stats.pruning.files_pruned, 2);
    }

    /// Writes one real file of `groups` row groups through the production
    /// writer recipe, one row group per supplied value block, and returns its
    /// bytes. Flushing between blocks is what makes the file multi-row-group:
    /// the production row-group target is 128 MiB of encoded bytes, so no
    /// size-driven fixture could produce two groups at unit scale.
    fn write_grouped_fixture(schema: &SchemaRef, blocks: &[RecordBatch]) -> bytes::Bytes {
        let properties = fixture_writer_properties(&["service_name".to_owned()]);
        let mut sink = Vec::new();
        let mut writer =
            parquet::arrow::ArrowWriter::try_new(&mut sink, Arc::clone(schema), Some(properties))
                .expect("grouped fixture writer");
        for block in blocks {
            writer.write(block).expect("grouped fixture write");
            writer.flush().expect("grouped fixture row-group flush");
        }
        writer.close().expect("grouped fixture close");
        bytes::Bytes::from(sink)
    }

    /// Builds one `service_name`/`value` batch of `rows` rows all carrying
    /// `service`, starting the integer column at `first`.
    fn service_block(schema: &SchemaRef, service: &str, first: i64, rows: i64) -> RecordBatch {
        RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(arrow::array::StringArray::from_iter_values(
                    (0..rows).map(|_| service),
                )) as ArrayRef,
                Arc::new(Int64Array::from_iter_values(first..first + rows)) as ArrayRef,
            ],
        )
        .expect("service block")
    }

    /// Assert every row group's `service_name` chunk carries both halves of
    /// the recipe an equality leaf depends on: a dictionary page and a Bloom
    /// filter.
    ///
    /// # Panics
    ///
    /// Panics when a group lacks the column, its dictionary, or its filter.
    fn assert_dictionary_bloom_groups(metadata: &parquet::file::metadata::ParquetMetaData) {
        for group in metadata.row_groups() {
            let column = group
                .columns()
                .iter()
                .find(|column| column.column_path().string() == "service_name")
                .expect("service_name chunk");
            let encodings = column.encodings().collect::<Vec<_>>();
            assert!(
                encodings.contains(&parquet::basic::Encoding::RLE_DICTIONARY)
                    || encodings.contains(&parquet::basic::Encoding::PLAIN_DICTIONARY),
                "service_name must be dictionary-encoded, saw {encodings:?}"
            );
            assert!(
                column.bloom_filter_offset().is_some(),
                "an allowlisted column must carry a Bloom filter"
            );
        }
    }

    /// Decode `groups` of `published` and return the `value` column, asserting
    /// every decoded row carries `service`.
    ///
    /// # Panics
    ///
    /// Panics when the object cannot be decoded, a column is missing or of an
    /// unexpected type, or a decoded row carries a different service.
    fn decoded_values_for_service(
        published: &bytes::Bytes,
        groups: Vec<usize>,
        service: &str,
    ) -> Vec<i64> {
        let decoded = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(
            published.clone(),
        )
        .expect("decode builder")
        .with_row_groups(groups)
        .build()
        .expect("decode reader")
        .collect::<Result<Vec<_>, _>>()
        .expect("decode rows");
        let mut decoded_values = Vec::new();
        for batch in &decoded {
            let services = batch
                .column_by_name("service_name")
                .expect("service column")
                .as_any()
                .downcast_ref::<arrow::array::StringArray>()
                .expect("service column is Utf8");
            let values = batch
                .column_by_name("value")
                .expect("value column")
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("value column is Int64");
            for row in 0..batch.num_rows() {
                assert_eq!(services.value(row), service);
                decoded_values.push(values.value(row));
            }
        }
        decoded_values
    }

    /// Prove the same recipe stays lossless once parquet-rs falls back off its
    /// dictionary, by writing `rows` all-distinct strings and reading them back.
    ///
    /// This is the other half of the dictionary decision: enabling dictionaries
    /// by default is only safe because overflow degrades to `PLAIN` rather than
    /// truncating or corrupting the column.
    ///
    /// # Panics
    ///
    /// Panics when the batch cannot be built, encoded, or decoded, or when any
    /// value does not survive the round trip.
    fn assert_high_cardinality_round_trips(schema: &SchemaRef, rows: i64) {
        let unique = (0..rows)
            .map(|row| format!("service-{row}"))
            .collect::<Vec<_>>();
        let batch = RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(arrow::array::StringArray::from_iter_values(unique.iter())) as ArrayRef,
                Arc::new(Int64Array::from_iter_values(0..rows)) as ArrayRef,
            ],
        )
        .expect("high-cardinality batch");
        let wide = write_grouped_fixture(schema, std::slice::from_ref(&batch));
        let wide_rows =
            parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(wide)
                .expect("wide decode builder")
                .build()
                .expect("wide decode reader")
                .collect::<Result<Vec<_>, _>>()
                .expect("wide decode rows");
        let mut wide_services = Vec::with_capacity(unique.len());
        for batch in &wide_rows {
            let services = batch
                .column_by_name("service_name")
                .expect("service column")
                .as_any()
                .downcast_ref::<arrow::array::StringArray>()
                .expect("service column is Utf8");
            for row in 0..batch.num_rows() {
                wide_services.push(services.value(row).to_owned());
            }
        }
        assert_eq!(
            wide_services, unique,
            "dictionary overflow must fall back to PLAIN without losing a row"
        );
    }

    /// Page selection measured on one production-recipe row group: an
    /// equality leaf on a sorted column skips every page whose index proves it
    /// cannot match, keeps strictly fewer rows than the group, and still
    /// yields the one matching row when the reader applies the selection.
    #[test]
    fn page_index_selects_only_the_matching_pages() {
        use parquet::arrow::arrow_reader::{ArrowReaderOptions, ParquetRecordBatchReaderBuilder};
        const ROWS: i64 = 100_000;
        const TARGET: i64 = 54_321;
        let schema = Arc::new(Schema::new(vec![
            Field::new("service_name", DataType::Utf8, false),
            Field::new("value", DataType::Int64, false),
        ]));
        let published =
            write_grouped_fixture(&schema, &[service_block(&schema, "checkout", 0, ROWS)]);
        let filter = col("value").eq(lit(TARGET));

        let (mut groups, skipped) =
            hot_file_plan(&published, &schema, Some(&filter)).select_pages(vec![0]);
        let Some((0, Some(selection))) = groups.pop().filter(|_| groups.is_empty()) else {
            panic!("the sorted column's page index excludes pages of group 0 alone");
        };
        let kept = selection.row_count();
        assert!(
            kept > 0 && kept < usize::try_from(ROWS).expect("fixture rows fit usize"),
            "kept {kept} of {ROWS} rows"
        );

        let matching: usize = ParquetRecordBatchReaderBuilder::try_new_with_options(
            published.clone(),
            ArrowReaderOptions::new()
                .with_page_index_policy(parquet::file::metadata::PageIndexPolicy::Optional),
        )
        .expect("reader builder")
        .with_row_groups(vec![0])
        .with_row_selection(selection)
        .build()
        .expect("selected reader")
        .map(|batch| {
            let batch = batch.expect("selected batch");
            batch
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("value column")
                .iter()
                .filter(|value| *value == Some(TARGET))
                .count()
        })
        .sum();
        assert_eq!(matching, 1, "the selection must keep the matching row");
        let (groups, none_skipped) = hot_file_plan(&published, &schema, None).select_pages(vec![0]);
        assert!(
            groups == vec![(0, None)] && none_skipped == 0,
            "an empty conjunction leaves the reader unchanged"
        );
        assert_eq!(
            skipped,
            usize::try_from(ROWS).expect("fixture rows fit usize") - kept
        );
    }

    /// Row-group min/max pruning measured on a real two-row-group file written
    /// by the production recipe: the file's low-cardinality `service_name`
    /// column is dictionary-encoded and carries a Bloom filter, but the two
    /// groups hold disjoint values, so the equality leaf retains exactly one
    /// group on min/max statistics alone. No Bloom filter is read here;
    /// `DataFusion`'s Parquet scan owns Bloom pruning. The retained group's
    /// compressed bytes are strictly fewer than the whole file's, and the
    /// decoded rows are exactly the matching rows. A
    /// high-cardinality column in the same recipe stays lossless after
    /// parquet-rs falls back off its dictionary.
    ///
    /// # Panics
    ///
    /// Panics when the fixture footer does not decode, when the file is not two
    /// dictionary-encoded, Bloom-filtered groups, when the equality leaf does not
    /// retain exactly the first group, when the retained bytes are not strictly
    /// fewer than the file's, or when the decoded or high-cardinality rows differ
    /// from what was written.
    #[test]
    fn dictionary_recipe_row_group_min_max_pruning_contract() {
        const BLOCK_ROWS: i64 = 2_048;

        let schema: SchemaRef = Arc::new(Schema::new(vec![
            Field::new("service_name", DataType::Utf8, false),
            Field::new("value", DataType::Int64, false),
        ]));
        let published = write_grouped_fixture(
            &schema,
            &[
                service_block(&schema, "checkout", 0, BLOCK_ROWS),
                service_block(&schema, "shipping", BLOCK_ROWS, BLOCK_ROWS),
            ],
        );
        let metadata = parquet::file::metadata::ParquetMetaDataReader::new()
            .parse_and_finish(&published)
            .expect("valid Parquet footer");

        assert_eq!(metadata.num_row_groups(), 2, "fixture must have two groups");
        assert_dictionary_bloom_groups(&metadata);

        let filter = col("service_name").eq(lit("checkout"));
        let selection = hot_file_plan(&published, &schema, Some(&filter))
            .select_row_groups((0..metadata.num_row_groups()).collect());
        assert_eq!(selection, vec![0]);

        let group_bytes = |index: usize| -> i64 { metadata.row_group(index).compressed_size() };
        let scanned: i64 = selection.iter().map(|index| group_bytes(*index)).sum();
        let whole_file: i64 = (0..metadata.num_row_groups()).map(group_bytes).sum();
        assert!(
            scanned < whole_file,
            "pruning must scan strictly fewer bytes: {scanned} vs {whole_file}"
        );

        let decoded_values = decoded_values_for_service(&published, selection.clone(), "checkout");
        assert_eq!(decoded_values, (0..BLOCK_ROWS).collect::<Vec<_>>());

        assert_high_cardinality_round_trips(&schema, BLOCK_ROWS);
    }

    /// Writes one production-recipe file of two row groups whose 16-byte
    /// `trace_id` values interleave, so each group's min/max spans the other
    /// group's ids, with a Bloom filter on `trace_id` only.
    ///
    /// Returns the encoded file and every written id, group by group.
    ///
    /// # Panics
    ///
    /// Panics when the fixture batch cannot be built or encoded.
    fn write_trace_id_fixture() -> (Bytes, Vec<Vec<[u8; 16]>>) {
        let schema = trace_id_schema();
        // Group `g` holds the ids whose big-endian tail is `4k + 2g`: both
        // groups span nearly the same range and every odd tail is unwritten,
        // so statistics alone retain both groups for any id between them.
        let groups = (0..2_u16)
            .map(|group| {
                (0..100_u16)
                    .map(|k| trace_id_with_tail(4 * k + 2 * group))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let blocks = groups
            .iter()
            .map(|ids| {
                RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![
                        Arc::new(
                            FixedSizeBinaryArray::try_from_iter(ids.iter())
                                .expect("16-byte trace ids"),
                        ) as ArrayRef,
                        Arc::new(arrow::array::Float64Array::from_iter_values(
                            ids.iter().map(|id| f64::from(id[15])),
                        )) as ArrayRef,
                    ],
                )
                .expect("trace id block")
            })
            .collect::<Vec<_>>();
        let properties = fixture_writer_properties(&["trace_id".to_owned()]);
        let mut sink = Vec::new();
        let mut writer =
            parquet::arrow::ArrowWriter::try_new(&mut sink, Arc::clone(&schema), Some(properties))
                .expect("trace id fixture writer");
        for block in &blocks {
            writer.write(block).expect("trace id fixture write");
            writer.flush().expect("trace id row-group flush");
        }
        writer.close().expect("trace id fixture close");
        (bytes::Bytes::from(sink), groups)
    }

    /// The `trace_id`/`score` schema [`write_trace_id_fixture`] writes.
    fn trace_id_schema() -> SchemaRef {
        Arc::new(Schema::new(vec![
            Field::new("trace_id", DataType::FixedSizeBinary(16), false),
            Field::new("score", DataType::Float64, false),
        ]))
    }

    /// Plans reading every `schema` column of the in-memory file `published`
    /// under `predicates`, through the same [`FileReadPlan`] the hot reader
    /// builds after footer discovery, page index included.
    ///
    /// # Panics
    ///
    /// Panics when the footer does not decode or the predicates do not compile
    /// against `schema`.
    fn hot_file_plan(published: &Bytes, schema: &SchemaRef, filter: Option<&Expr>) -> FileReadPlan {
        let reader = ArrowReaderMetadata::load(
            published,
            ArrowReaderOptions::new()
                .with_page_index_policy(parquet::file::metadata::PageIndexPolicy::Optional),
        )
        .expect("valid Parquet footer");
        let filter = filter.map(|filter| physical_filter(filter, schema));
        FileReadPlan::new(
            &reader,
            schema,
            datafusion::physical_expr::projection::ProjectionExprs::from_indices(
                &(0..schema.fields().len()).collect::<Vec<_>>(),
                schema,
            ),
            filter,
            20,
        )
        .expect("per-file read plan")
    }

    /// Builds one 16-byte trace id with a constant prefix and `tail` as its
    /// big-endian final two bytes.
    fn trace_id_with_tail(tail: u16) -> [u8; 16] {
        let mut id = [0x5a_u8; 16];
        id[14..].copy_from_slice(&tail.to_be_bytes());
        id
    }

    /// Binary statistics and page bounds prune by unsigned byte order: a
    /// `Bytes` leaf outside a group's `FIXED_LEN_BYTE_ARRAY` min/max excludes
    /// it, and invalid UTF-8 bytes compare as bytes rather than failing.
    ///
    /// # Panics
    ///
    /// Panics when the fixture footer does not decode or when a `Bytes` leaf
    /// outside both groups' binary bounds retains either group.
    #[test]
    fn binary_min_max_prunes_fixed_len_row_groups() {
        let (published, _) = write_trace_id_fixture();
        let bytes = |id: Vec<u8>| {
            lit(datafusion::scalar::ScalarValue::FixedSizeBinary(
                16,
                Some(id),
            ))
        };
        let above = col("trace_id").eq(bytes(vec![0xff; 16]));
        let plan = |filter: &Expr| {
            hot_file_plan(&published, &trace_id_schema(), Some(filter))
                .select_row_groups(vec![0, 1])
        };
        assert_eq!(plan(&above), Vec::<usize>::new());
        // Strictly below the smallest written id, so neither group can match.
        let below = col("trace_id").lt(bytes(trace_id_with_tail(0).to_vec()));
        assert_eq!(plan(&below), Vec::<usize>::new());
    }

    /// Builds the production hot scan over `files` stored under the
    /// warehouse `root`, read as [`FIXTURE_TENANT`].
    ///
    /// # Panics
    /// Panics when the scan does not plan.
    fn fixture_hot_scan(
        root: &std::path::Path,
        files: Vec<HotFileSource>,
        tenant: DataTenantId,
        schema: &SchemaRef,
        options: &ConfigOptions,
    ) -> Arc<dyn ExecutionPlan> {
        hot_parquet_scan(
            files,
            HotObjects::Warehouse(warehouse_objects(root)),
            tenant,
            schema,
            Some(FIXTURE_TIME_COLUMN),
            &Arc::new(options.clone()),
            None,
        )
        .expect("hot scan plans")
    }

    /// Compiles the logical `filter` against `schema` into the physical
    /// expression `DataFusion` would plan for it.
    ///
    /// # Panics
    /// Panics when `filter` does not compile against `schema`.
    fn physical_filter(filter: &Expr, schema: &SchemaRef) -> Arc<dyn PhysicalExpr> {
        datafusion::prelude::SessionContext::new()
            .create_physical_expr(
                filter.clone(),
                &datafusion::common::DFSchema::try_from(schema.as_ref().clone())
                    .expect("filter schema"),
            )
            .expect("physical filter")
    }

    /// Returns `scan` with `filter` pushed into it by `DataFusion`'s own
    /// `FilterPushdown`, the way an Oracle session plans a filtered read.
    ///
    /// # Panics
    /// Panics when the filter does not compile or push down.
    fn pushed_filter(
        scan: Arc<dyn ExecutionPlan>,
        filter: &Expr,
        options: &ConfigOptions,
    ) -> Arc<dyn ExecutionPlan> {
        use datafusion::physical_optimizer::PhysicalOptimizerRule as _;

        let predicate = physical_filter(filter, &scan.schema());
        datafusion::physical_optimizer::filter_pushdown::FilterPushdown::new()
            .optimize(
                Arc::new(
                    datafusion::physical_plan::filter::FilterExec::try_new(predicate, scan)
                        .expect("filter plans"),
                ),
                options,
            )
            .expect("filter pushdown")
    }

    /// Describes one fixture object at the warehouse key `name`.
    fn split_file(name: &str, size_bytes: usize) -> HotFileSource {
        HotFileSource {
            location: name.to_owned(),
            size_bytes,
            row_count: None,
            event_time: unusable_event_time(),
        }
    }

    /// A hot scan split across partitions reads every row exactly once.
    ///
    /// One multi-row-group file and one small file are planned, then split by
    /// `DataFusion`'s own file-scan repartitioning at several partition
    /// counts, including more partitions than row groups. The union of all
    /// partitions must equal the source rows.
    ///
    /// # Panics
    /// Panics when a row is missing or read twice at any partition count.
    #[tokio::test]
    async fn hot_parquet_split_partitions_read_every_row_once() {
        let root = tempfile::tempdir().expect("split fixture directory");
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let large: Vec<i64> = (0..11).collect();
        let small: Vec<i64> = vec![100, 101];
        let files = [("large.parquet", &large), ("small.parquet", &small)]
            .into_iter()
            .map(|(name, values)| {
                split_file(
                    name,
                    write_split_fixture(&root.path().join(name), &schema, values),
                )
            })
            .collect::<Vec<_>>();
        let mut expected = large.iter().chain(&small).copied().collect::<Vec<_>>();
        expected.sort_unstable();
        for partitions in [1, 2, 3, 4, 16] {
            let mut options = crate::resources::OracleSessionShape::for_test().config_options();
            options.execution.target_partitions = partitions;
            options.optimizer.repartition_file_min_size = 0;
            let scan = fixture_hot_scan(
                root.path(),
                files.clone(),
                *FIXTURE_TENANT,
                &schema,
                &options,
            );
            let scan = scan
                .repartitioned(partitions, &options)
                .expect("repartition")
                .unwrap_or(scan);
            let context = Arc::new(TaskContext::default());
            let mut actual = Vec::new();
            for partition in 0..scan.properties().partitioning.partition_count() {
                let stream = scan
                    .execute(partition, Arc::clone(&context))
                    .expect("split partition stream");
                actual.extend(collect_int64(stream).await);
            }
            actual.sort_unstable();
            assert_eq!(actual, expected, "{partitions} partitions");
        }
    }

    /// A hot scan given its row-group count splits into no more partitions
    /// than that, and still reads every row exactly once.
    ///
    /// One file of six two-row groups is planned with sixteen target
    /// partitions; without the cap the byte split would leave ten partitions
    /// that open the file and read nothing.
    ///
    /// # Panics
    /// Panics when the partition count exceeds the row groups or a row is
    /// missing or read twice.
    #[tokio::test]
    async fn hot_parquet_scan_caps_partitions_at_row_groups() {
        let root = tempfile::tempdir().expect("cap fixture directory");
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let values: Vec<i64> = (0..11).collect();
        let size = write_split_fixture(&root.path().join("large.parquet"), &schema, &values);
        let mut options = crate::resources::OracleSessionShape::for_test().config_options();
        options.execution.target_partitions = 16;
        options.optimizer.repartition_file_min_size = 0;
        let scan = hot_parquet_scan(
            vec![split_file("large.parquet", size)],
            HotObjects::Warehouse(warehouse_objects(root.path())),
            *FIXTURE_TENANT,
            &schema,
            Some(FIXTURE_TIME_COLUMN),
            &Arc::new(options),
            Some(6),
        )
        .expect("capped hot scan plans");

        let partitions = scan.properties().partitioning.partition_count();
        let context = Arc::new(TaskContext::default());
        let mut actual = Vec::new();
        for partition in 0..partitions {
            let stream = scan
                .execute(partition, Arc::clone(&context))
                .expect("capped partition stream");
            actual.extend(collect_int64(stream).await);
        }
        actual.sort_unstable();

        assert_eq!(partitions, 6);
        assert_eq!(actual, values);
    }

    /// A hot object whose footer is missing or names a foreign tenant fails
    /// the scan with the tenant invariant before any row is yielded.
    ///
    /// The first file is written by the fixture tenant but read under another
    /// tenant's authenticated binding; the second carries no footer tenant at
    /// all. Both must refuse with [`BifrostError::QueryTenantInvariant`] and
    /// yield zero rows, so no per-row check is needed downstream.
    ///
    /// # Panics
    ///
    /// Panics when either object yields a row, completes without error, or
    /// fails with anything other than the tenant invariant.
    #[tokio::test]
    async fn hot_parquet_refuses_foreign_or_missing_footer_tenant_before_any_row() {
        let root = tempfile::tempdir().expect("tenant fixture directory");
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let foreign_size =
            write_split_fixture(&root.path().join("foreign.parquet"), &schema, &[1, 2, 3]);
        let missing_path = root.path().join("missing.parquet");
        let mut writer = parquet::arrow::ArrowWriter::try_new(
            File::create(&missing_path).expect("missing-tenant fixture file"),
            Arc::clone(&schema),
            None,
        )
        .expect("missing-tenant fixture writer");
        writer
            .write(
                &RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![Arc::new(Int64Array::from(vec![4, 5])) as ArrayRef],
                )
                .expect("missing-tenant fixture batch"),
            )
            .expect("missing-tenant fixture write");
        writer.close().expect("missing-tenant fixture close");
        let missing_size = usize::try_from(
            std::fs::metadata(&missing_path)
                .expect("missing-tenant fixture size")
                .len(),
        )
        .expect("fixture size fits usize");
        for (name, size_bytes, tenant) in [
            ("foreign.parquet", foreign_size, DataTenantId::new_v7()),
            ("missing.parquet", missing_size, *FIXTURE_TENANT),
        ] {
            let scan = fixture_hot_scan(
                root.path(),
                vec![split_file(name, size_bytes)],
                tenant,
                &schema,
                &crate::resources::OracleSessionShape::for_test().config_options(),
            );
            let mut stream = scan
                .execute(0, Arc::new(TaskContext::default()))
                .expect("tenant fixture stream");
            let mut rows = 0;
            let mut refusal = None;
            while let Some(batch) = stream.next().await {
                match batch {
                    Ok(batch) => rows += batch.num_rows(),
                    Err(error) => {
                        refusal = Some(error);
                        break;
                    }
                }
            }
            assert_eq!(rows, 0, "an unproven file yields no row");
            let refusal = refusal.expect("an unproven file fails the scan");
            assert!(
                is_tenant_invariant_error(&refusal),
                "an unproven file is a tenant refusal, saw {refusal}"
            );
        }
    }

    /// A Vortex stage scan crosses the wire with the stage codec and reads its
    /// warehouse object only as the tenant a worker binds it to.
    ///
    /// The planned scan, its pushed predicate and projection included, is
    /// round-tripped through the stage codec as a distributed stage reaches a
    /// worker, which drops its reads. Bound for the fixture tenant it returns
    /// exactly what the leader's own scan returns; bound for another tenant it
    /// is refused as a tenant invariant.
    ///
    /// # Panics
    ///
    /// Panics when the scan does not round-trip, the proven tenant reads other
    /// rows than the leader, or the foreign tenant reads a row or is not
    /// refused.
    #[tokio::test]
    async fn decoded_vortex_stage_scans_read_only_as_the_bound_tenant() {
        use datafusion_proto::bytes::{
            physical_plan_from_bytes_with_extension_codec,
            physical_plan_to_bytes_with_extension_codec,
        };

        let batch = super::super::vortex_scan::tests::large_batch(20_000);
        let table = super::super::nested_pushdown::tests::HotTable::new_vortex(
            &bytes::Bytes::from(crate::vortex::tests::write_sealed(
                &batch,
                &[],
                *FIXTURE_TENANT,
            )),
            batch.schema(),
        );
        let sql = "SELECT name FROM t WHERE id >= 19990 ORDER BY name";
        let expected = table.sql(sql).await;
        assert_eq!(
            expected.num_rows(),
            10,
            "the leader's scan keeps the predicate's rows"
        );

        let codec = super::super::vortex_scan::vortex_stage_codec();
        let context = table.context().task_ctx();
        let decoded = physical_plan_from_bytes_with_extension_codec(
            &physical_plan_to_bytes_with_extension_codec(table.plan(sql).await, &codec)
                .expect("the stage encodes"),
            &context,
            &codec,
        )
        .expect("the stage decodes");

        let proven = TenantWarehouseReads::new(Arc::clone(table.warehouse()), *FIXTURE_TENANT)
            .bind(Arc::clone(&decoded))
            .expect("the proven tenant binds");
        let read = datafusion::physical_plan::collect(proven, Arc::clone(&context))
            .await
            .expect("the proven tenant reads");
        assert_eq!(
            arrow::compute::concat_batches(&expected.schema(), &read).expect("rows"),
            expected,
            "the bound stage reads what the leader reads"
        );

        let foreign =
            TenantWarehouseReads::new(Arc::clone(table.warehouse()), DataTenantId::new_v7())
                .bind(decoded)
                .expect("a foreign tenant binds");
        let mut stream = foreign.execute(0, context).expect("foreign stream");
        let refusal = loop {
            match stream.next().await {
                Some(Ok(batch)) => assert_eq!(batch.num_rows(), 0, "a foreign tenant reads no row"),
                Some(Err(error)) => break error,
                None => panic!("a foreign tenant's read must fail"),
            }
        };
        assert!(
            is_tenant_invariant_error(&refusal),
            "a foreign tenant is a tenant refusal, saw {refusal}"
        );
    }

    /// A recorded row count is inexact scan statistics, so `DataFusion` can
    /// never answer `count(*)` from it without opening the file and proving
    /// its footer tenant.
    ///
    /// # Panics
    ///
    /// Panics when the scan does not plan or reports the count as exact.
    #[test]
    fn hot_scan_row_counts_never_answer_a_query_unopened() {
        let root = tempfile::tempdir().expect("statistics fixture directory");
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let size = write_split_fixture(&root.path().join("counted.parquet"), &schema, &[1, 2, 3]);
        let scan = fixture_hot_scan(
            root.path(),
            vec![HotFileSource {
                row_count: Some(3),
                ..split_file("counted.parquet", size)
            }],
            *FIXTURE_TENANT,
            &schema,
            &crate::resources::OracleSessionShape::for_test().config_options(),
        );
        assert_eq!(
            datafusion::physical_plan::StatisticsContext::new()
                .compute(
                    scan.as_ref(),
                    &datafusion::physical_plan::StatisticsArgs::new()
                )
                .expect("scan statistics")
                .num_rows,
            Precision::Inexact(3)
        );
    }

    /// A field of a null struct is null on the hot read path: the required
    /// child's placeholder under a null parent is never stored in Parquet, so
    /// neither statistics pruning nor the decoder row filter may observe it.
    /// `point.x IS NULL` keeps exactly the parentless row and `point.x = 0`
    /// keeps none, whether row groups are pruned by statistics first or every
    /// group is decoded through the row filter alone.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot be written or read, or when either
    /// predicate keeps a row other than the expected ones.
    #[tokio::test]
    async fn struct_fields_of_null_parents_are_null_with_and_without_pruning() {
        let point = Field::new(
            "point",
            DataType::Struct(vec![Field::new("x", DataType::Int64, false)].into()),
            true,
        );
        let schema: SchemaRef = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            point,
        ]));
        let points = arrow::array::StructArray::new(
            vec![Field::new("x", DataType::Int64, false)].into(),
            vec![Arc::new(Int64Array::from(vec![5, 0])) as ArrayRef],
            Some(arrow::buffer::NullBuffer::from(vec![true, false])),
        );
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(vec![1, 2])), Arc::new(points)],
        )
        .expect("fixture batch");
        let root = tempfile::tempdir().expect("struct fixture directory");
        let path = root.path().join("points.parquet");
        let mut writer = parquet::arrow::ArrowWriter::try_new(
            File::create(&path).expect("fixture file"),
            Arc::clone(&schema),
            Some(fixture_writer_properties(&[])),
        )
        .expect("fixture writer");
        writer.write(&batch).expect("fixture write");
        writer.close().expect("fixture close");
        let size = usize::try_from(std::fs::metadata(&path).expect("fixture size").len())
            .expect("fixture size fits usize");

        let leaf = || datafusion::functions::core::expr_fn::get_field(col("point"), "x");
        for (predicate, expected) in [
            (leaf().is_null(), vec![2_i64]),
            (leaf().eq(lit(0_i64)), vec![]),
        ] {
            for prune in [true, false] {
                let mut options = crate::resources::OracleSessionShape::for_test().config_options();
                options.execution.parquet.pruning = prune;
                let scan = pushed_filter(
                    fixture_hot_scan(
                        root.path(),
                        vec![split_file("points.parquet", size)],
                        *FIXTURE_TENANT,
                        &schema,
                        &options,
                    ),
                    &predicate,
                    &options,
                );
                let ids = collect_int64(
                    scan.execute(0, Arc::new(TaskContext::default()))
                        .expect("struct fixture stream"),
                )
                .await;
                assert_eq!(ids, expected, "{predicate} prune={prune}");
            }
        }
    }

    /// A filter on a column whose file field carries metadata the table field
    /// lacks prunes exactly as it does on an untagged file.
    ///
    /// Each file is written with `service_name` untagged, tagged with the
    /// historical `wyrd:sensitive` key, or tagged with a neutral key, and is
    /// read through the production hot scan against the untagged table
    /// schema. Absent `IN` lists of 1, 3, 4, 8 and 32 values, each value
    /// inside the group's min/max and proven absent by its Bloom filter, must
    /// return nothing and be excluded by the Bloom filter alone, with no
    /// statistics exclusion. A present four-value list returns its exact rows,
    /// duplicates included. On a nullable file, `IN` and `NOT IN` lists
    /// holding NULL keep SQL's three-valued results, and `IS NULL` /
    /// `IS NOT NULL` exclude the group their null counts rule out.
    ///
    /// # Panics
    ///
    /// Panics when a fixture cannot be written or read, a probe is not
    /// Bloom-negative, or any result or pruning count differs.
    #[tokio::test]
    async fn metadata_only_schema_differences_preserve_pruning() {
        let table: SchemaRef = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("service_name", DataType::Utf8, true),
        ]));
        let root = tempfile::tempdir().expect("metadata fixture directory");
        for tag in [None, Some("wyrd:sensitive"), Some("fixture:note")] {
            let file = Arc::new(Schema::new(vec![
                table.field(0).clone(),
                table.field(1).clone().with_metadata(
                    tag.map(|key| HashMap::from([(key.to_owned(), "true".to_owned())]))
                        .unwrap_or_default(),
                ),
            ]));
            let label = tag.unwrap_or("untagged");

            // One row group of `svc-000`, `svc-010`, ... `svc-400`, with
            // `svc-040` written twice.
            let services = (0..=40)
                .map(|step| Some(format!("svc-{:03}", step * 10)))
                .chain([Some("svc-040".to_owned())])
                .collect::<Vec<_>>();
            let bloom_name = format!("bloom-{label}.parquet");
            let bloom = write_service_groups(root.path(), &bloom_name, &file, &[&services]);
            let probes = (1..400)
                .filter(|value| value % 10 != 0)
                .map(|value| format!("svc-{value:03}"))
                .filter(|probe| !bloom_may_contain(&bloom.1, 0, probe))
                .take(32)
                .collect::<Vec<_>>();
            assert_eq!(probes.len(), 32, "{label}: 32 Bloom-negative probes");
            for size in [1, 3, 4, 8, 32] {
                let list = probes[..size]
                    .iter()
                    .map(|probe| lit(probe.clone()))
                    .collect();
                let (ids, pruning) = scan_service_ids(
                    root.path(),
                    &bloom_name,
                    bloom.0,
                    &table,
                    &col("service_name").in_list(list, false),
                )
                .await;
                assert_eq!(ids, Vec::<i64>::new(), "{label}: absent {size}");
                assert_eq!(
                    (pruning.row_groups_pruned_bloom, pruning.row_groups_pruned),
                    (1, 1),
                    "{label}: absent {size} must fall to the Bloom filter alone"
                );
            }
            let present = ["svc-040", "svc-100", "svc-999", "svc-005"]
                .map(lit)
                .to_vec();
            let (ids, _) = scan_service_ids(
                root.path(),
                &bloom_name,
                bloom.0,
                &table,
                &col("service_name").in_list(present, false),
            )
            .await;
            assert_eq!(ids, vec![4, 10, 41], "{label}: present four-value list");

            // Groups of mixed, all-null, and null-free values.
            let nulls_name = format!("nulls-{label}.parquet");
            let nulls = write_service_groups(
                root.path(),
                &nulls_name,
                &file,
                &[
                    &[Some("svc-000".to_owned()), None, Some("svc-010".to_owned())],
                    &[None, None],
                    &[Some("svc-020".to_owned()), Some("svc-030".to_owned())],
                ],
            );
            let null = || lit(datafusion::common::ScalarValue::Utf8(None));
            for (predicate, expected, pruned) in [
                (
                    col("service_name").in_list(vec![lit("svc-000"), null()], false),
                    vec![0],
                    None,
                ),
                (
                    col("service_name").in_list(vec![lit("svc-000"), null()], true),
                    vec![],
                    None,
                ),
                (col("service_name").is_null(), vec![1, 3, 4], Some(1)),
                (col("service_name").is_not_null(), vec![0, 2, 5, 6], Some(1)),
            ] {
                let (ids, pruning) =
                    scan_service_ids(root.path(), &nulls_name, nulls.0, &table, &predicate).await;
                assert_eq!(ids, expected, "{label}: {predicate}");
                if let Some(pruned) = pruned {
                    assert_eq!(
                        (pruning.row_groups_pruned, pruning.row_groups_pruned_bloom),
                        (pruned, 0),
                        "{label}: {predicate} must prune by null counts"
                    );
                }
            }
        }
    }

    /// Writes one `id`/`service_name` file of one row group per entry of
    /// `groups` under `root`, numbering ids from zero across groups, with a
    /// Bloom filter on `service_name`. Returns its size and bytes.
    ///
    /// # Panics
    ///
    /// Panics when the file cannot be written.
    fn write_service_groups(
        root: &std::path::Path,
        name: &str,
        schema: &SchemaRef,
        groups: &[&[Option<String>]],
    ) -> (usize, Bytes) {
        let mut sink = Vec::new();
        let mut writer = parquet::arrow::ArrowWriter::try_new(
            &mut sink,
            Arc::clone(schema),
            Some(fixture_writer_properties(&["service_name".to_owned()])),
        )
        .expect("service fixture writer");
        let mut next = 0_i64;
        for group in groups {
            let ids = next..next + i64::try_from(group.len()).expect("group fits i64");
            next = ids.end;
            let batch = RecordBatch::try_new(
                Arc::clone(schema),
                vec![
                    Arc::new(Int64Array::from_iter_values(ids)) as ArrayRef,
                    Arc::new(StringArray::from(group.to_vec())) as ArrayRef,
                ],
            )
            .expect("service fixture batch");
            writer.write(&batch).expect("service fixture write");
            writer.flush().expect("service fixture row-group flush");
        }
        writer.close().expect("service fixture close");
        std::fs::write(root.join(name), &sink).expect("service fixture file");
        (sink.len(), Bytes::from(sink))
    }

    /// Whether row group `group`'s `service_name` Bloom filter may contain
    /// `value`.
    ///
    /// # Panics
    ///
    /// Panics when the file or its Bloom filter cannot be read.
    fn bloom_may_contain(bytes: &Bytes, group: usize, value: &str) -> bool {
        use parquet::file::reader::FileReader as _;

        let reader = parquet::file::serialized_reader::SerializedFileReader::new_with_options(
            bytes.clone(),
            parquet::file::serialized_reader::ReadOptionsBuilder::new()
                .with_reader_properties(
                    parquet::file::properties::ReaderProperties::builder()
                        .set_read_bloom_filter(true)
                        .build(),
                )
                .build(),
        )
        .expect("Bloom fixture reader");
        reader
            .get_row_group(group)
            .expect("Bloom fixture group")
            .get_column_bloom_filter(1)
            .expect("service_name carries a Bloom filter")
            .check(&value)
    }

    /// Runs `filter`, simplified as the logical optimizer simplifies a query's
    /// filter, through the production hot scan of fixture `name` read as
    /// `schema`, returning the sorted ids and the scan's pruning evidence.
    ///
    /// The simplifier is what rewrites an `IN` list of at most three values
    /// into equalities, so the scan sees the shape a SQL query plans.
    ///
    /// # Panics
    ///
    /// Panics when the filter does not simplify or the scan fails.
    async fn scan_service_ids(
        root: &std::path::Path,
        name: &str,
        size: usize,
        schema: &SchemaRef,
        filter: &Expr,
    ) -> (Vec<i64>, PruningEvidence) {
        let filter = datafusion::optimizer::simplify_expressions::ExprSimplifier::new(
            datafusion::logical_expr::simplify::SimplifyContext::builder()
                .with_schema(Arc::new(
                    datafusion::common::DFSchema::try_from(schema.as_ref().clone())
                        .expect("filter schema"),
                ))
                .build(),
        )
        .simplify(filter.clone())
        .expect("filter simplifies");
        let filter = &filter;
        let options = crate::resources::OracleSessionShape::for_test().config_options();
        let plan = pushed_filter(
            fixture_hot_scan(
                root,
                vec![split_file(name, size)],
                *FIXTURE_TENANT,
                schema,
                &options,
            ),
            filter,
            &options,
        );
        let batches =
            datafusion::physical_plan::collect(Arc::clone(&plan), Arc::new(TaskContext::default()))
                .await
                .expect("service fixture scan");
        let mut ids = batches
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("id is Int64")
                    .values()
                    .to_vec()
            })
            .collect::<Vec<_>>();
        ids.sort_unstable();
        let mut leaf = plan;
        while let Some(child) = leaf.children().first().map(|child| Arc::clone(*child)) {
            leaf = child;
        }
        let metrics = leaf.metrics().expect("the hot scan records metrics");
        (ids, parquet_pruning(&metrics))
    }

    /// One retained plan reads its batch size and bound sources only from the
    /// task it is executed with.
    ///
    /// A physical root is built before admission, so the same hot scan
    /// instance, reset between runs as `DataFusion` requires, is executed
    /// under two task contexts and must split at each task's own batch size. A
    /// whole retained root is then planned on a sentinel planning runtime,
    /// bound once through the session lock, and executed on a distinct
    /// admitted runtime.
    ///
    /// # Panics
    ///
    /// Panics when planning, binding validation, or execution violates any of
    /// those contracts.
    #[tokio::test]
    async fn retained_plan_uses_admitted_task_context_only() {
        let fixture = build_hot_batch_fixture();
        let rows = usize::try_from(HOT_BATCH_FIXTURE_ROWS).expect("fixture rows fit usize");
        let root = fixture.path.parent().expect("fixture directory");
        let name = fixture
            .path
            .file_name()
            .expect("fixture name")
            .to_string_lossy()
            .into_owned();
        let retained = fixture_hot_scan(
            root,
            vec![split_file(&name, fixture.bytes.len())],
            *FIXTURE_TENANT,
            &fixture.schema,
            &crate::resources::OracleSessionShape::for_test().config_options(),
        );
        for (batch_size, expected_batches) in [(8_usize, 8_usize), (8_192, 1)] {
            let task = datafusion::execution::context::SessionContext::new_with_config(
                crate::resources::OracleSessionShape::for_test()
                    .session_config()
                    .with_batch_size(batch_size),
            )
            .task_ctx();
            // A file scan owns one execution's shared work queue, so each run
            // starts from `DataFusion`'s own reset of the same plan instance.
            let batches = datafusion::physical_plan::common::collect(
                Arc::clone(&retained)
                    .reset_state()
                    .expect("reset retained scan")
                    .execute(0, task)
                    .expect("admitted hot stream"),
            )
            .await
            .expect("admitted hot rows");
            assert_eq!(batches.len(), expected_batches, "batch size {batch_size}");
            assert_eq!(
                batches.iter().map(RecordBatch::num_rows).sum::<usize>(),
                rows
            );
        }

        assert_retained_root_binds_once().await;
    }

    /// A closed event-time predicate skips every hot file whose bounds
    /// exclude it before its footer is read, and keeps a file whose bounds
    /// touch the window or are unusable.
    ///
    /// The disjoint file does not exist, so reading its footer would fail the
    /// scan: a clean result proves `DataFusion`'s file pruner skipped it from
    /// the statistics [`HotFileSource::statistics`] attaches.
    ///
    /// # Panics
    /// Panics when the scan fails, returns the wrong rows, or prunes other
    /// than the one disjoint file.
    #[tokio::test]
    async fn event_time_predicate_skips_disjoint_hot_files_before_any_footer_open() {
        use datafusion::scalar::ScalarValue;

        let lower = 1_787_493_600_000_000_i64;
        let upper = 1_787_497_200_000_000_i64;
        let zone: Arc<str> = "UTC".into();
        let schema = Arc::new(Schema::new(vec![Field::new(
            FIXTURE_TIME_COLUMN,
            DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, Some(zone.clone())),
            false,
        )]));
        let root = tempfile::tempdir().expect("event-time fixture directory");
        let bounded =
            |min_micros, max_micros| crate::catalog::event_time::EventTimeStatistics::Bounded {
                min_micros,
                max_micros,
            };
        let written = |name: &str, values: &[i64], event_time| HotFileSource {
            event_time,
            ..split_file(
                name,
                write_split_fixture(&root.path().join(name), &schema, values),
            )
        };
        let files = vec![
            written(
                "overlapping.parquet",
                &[lower, upper],
                bounded(lower, upper),
            ),
            // Touches the upper endpoint exactly; closed intervals overlap.
            written(
                "endpoint.parquet",
                &[upper, upper + 9],
                bounded(upper, upper + 9),
            ),
            written("unusable.parquet", &[lower + 1, 0], unusable_event_time()),
            HotFileSource {
                event_time: bounded(0, lower - 1),
                ..split_file("disjoint.parquet", 4_096)
            },
        ];
        let options = crate::resources::OracleSessionShape::for_test().config_options();
        let bound = |micros| {
            lit(ScalarValue::TimestampMicrosecond(
                Some(micros),
                Some(zone.clone()),
            ))
        };
        let filter = col(FIXTURE_TIME_COLUMN)
            .gt_eq(bound(lower))
            .and(col(FIXTURE_TIME_COLUMN).lt_eq(bound(upper)));
        let plan = pushed_filter(
            fixture_hot_scan(root.path(), files, *FIXTURE_TENANT, &schema, &options),
            &filter,
            &options,
        );
        let batches =
            datafusion::physical_plan::collect(Arc::clone(&plan), Arc::new(TaskContext::default()))
                .await
                .expect("event-time scan reads");
        let mut values = batches
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<arrow::array::TimestampMicrosecondArray>()
                    .expect("event time stays a microsecond timestamp")
                    .values()
                    .to_vec()
            })
            .collect::<Vec<_>>();
        values.sort_unstable();
        assert_eq!(values, vec![lower, lower + 1, upper, upper]);

        // The filter either sits in the scan or stays directly above it.
        let scan = match plan.downcast_ref::<DataSourceExec>() {
            Some(_) => &plan,
            None => plan.children()[0],
        };
        let files_pruned = match scan
            .metrics()
            .and_then(|metrics| metrics.sum_by_name("files_ranges_pruned_statistics"))
        {
            Some(MetricValue::PruningMetrics {
                pruning_metrics, ..
            }) => pruning_metrics.pruned(),
            _ => 0,
        };
        assert_eq!(files_pruned, 1, "only the disjoint file is skipped");
        // Exact merged bounds would let `min`/`max` be answered unopened,
        // skipping the footer tenant proof.
        let statistics = datafusion::physical_plan::StatisticsContext::new()
            .compute(
                scan.as_ref(),
                &datafusion::physical_plan::StatisticsArgs::new(),
            )
            .expect("scan statistics");
        assert!(
            !statistics.column_statistics[0]
                .min_value
                .is_exact()
                .unwrap_or(false),
            "{statistics:?}"
        );
    }

    /// Writes `values` as a Parquet file with two-row row groups.
    ///
    /// # Panics
    ///
    /// Panics when the batch, file, or Parquet writer cannot be created or
    /// closed, or when the written size does not fit `usize`.
    fn write_split_fixture(path: &std::path::Path, schema: &SchemaRef, values: &[i64]) -> usize {
        let batch = RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                cast(
                    &Int64Array::from(values.to_vec()),
                    schema.field(0).data_type(),
                )
                .expect("split fixture values cast to the schema"),
            ],
        )
        .expect("split fixture batch");
        let properties = parquet::file::properties::WriterProperties::builder()
            .set_max_row_group_row_count(Some(2))
            .set_key_value_metadata(Some(vec![crate::parquet::footer::tenant_key_value(
                *FIXTURE_TENANT,
            )]))
            .build();
        let mut writer = parquet::arrow::ArrowWriter::try_new(
            File::create(path).expect("split fixture file"),
            Arc::clone(schema),
            Some(properties),
        )
        .expect("split fixture writer");
        writer.write(&batch).expect("split fixture write");
        writer.close().expect("split fixture close");
        usize::try_from(std::fs::metadata(path).expect("split fixture size").len())
            .expect("split fixture size fits usize")
    }

    /// Collects every `Int64` value one stream yields.
    ///
    /// # Panics
    ///
    /// Panics when the stream yields an error or a non-`Int64` first column.
    async fn collect_int64(
        mut stream: datafusion::execution::SendableRecordBatchStream,
    ) -> Vec<i64> {
        let mut values = Vec::new();
        while let Some(batch) = stream.next().await {
            let batch = batch.expect("split partition batch");
            values.extend(
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("split values remain Int64")
                    .values()
                    .iter()
                    .copied(),
            );
        }
        values
    }

    /// Owns deterministic Parquet bytes used by the terminal-owner hot test.
    pub(in crate::oracle) struct HotCausalFixture {
        /// Temporary directory retaining the source file for the fixture lifetime.
        pub(in crate::oracle) _directory: tempfile::TempDir,
        /// Source location supplied to the production hot execution plan.
        pub(in crate::oracle) path: std::path::PathBuf,
        /// Arrow schema used to write and decode the source.
        pub(in crate::oracle) schema: SchemaRef,
        /// Serialized Parquet bytes returned by deterministic reader overrides.
        pub(in crate::oracle) bytes: bytes::Bytes,
    }

    /// The projection closure is the scan output, in that order, stably
    /// deduplicated, and never empty.
    ///
    /// Order is part of the contract, not an implementation detail: the
    /// closure is hashed into the assignment-authority digest, so two
    /// components deriving the same set in a different order would produce
    /// different digests and refuse each other's assignments.
    #[test]
    fn projection_closure_order_is_stable() {
        let physical_schema = Schema::new(vec![
            Field::new("service_name", DataType::Utf8, true),
            Field::new("duration_ms", DataType::Int64, true),
            Field::new("event_time", DataType::Int64, true),
        ]);
        // Projection-closure order: requested scan output, stably deduplicated.
        let projection = vec![
            physical_schema.index_of("duration_ms").unwrap(),
            physical_schema.index_of("event_time").unwrap(),
            physical_schema.index_of("duration_ms").unwrap(),
        ];
        let closure = required_columns_closure(
            &scan_output_names(&physical_schema, Some(&projection)).expect("valid ordinals"),
            FIXTURE_TIME_COLUMN,
        );
        assert_eq!(
            closure,
            vec!["duration_ms".to_string(), "event_time".to_string()]
        );

        // A `None` projection closes over every table column.
        let full_closure = required_columns_closure(
            &scan_output_names(&physical_schema, None).expect("full projection"),
            FIXTURE_TIME_COLUMN,
        );
        assert_eq!(
            full_closure,
            vec![
                "service_name".to_string(),
                "duration_ms".to_string(),
                "event_time".to_string(),
            ]
        );

        // A `count(*)` scan requests no column, so its closure reads the
        // always-present time column rather than producing zero-column leaves.
        let count_closure = required_columns_closure(
            &scan_output_names(&physical_schema, Some(&Vec::new())).expect("empty projection"),
            FIXTURE_TIME_COLUMN,
        );
        assert_eq!(count_closure, vec!["event_time".to_string()]);
    }

    /// Only a missing pinned object is classified as a stale-object race; any
    /// other storage failure keeps its outage classification.
    ///
    /// This is the seam `iceberg_datafusion_error` uses to decide whether a
    /// vanished Iceberg object is retryable state or a genuine backend failure,
    /// so both the positive filesystem cause and a negative sibling cause are
    /// pinned here.
    #[test]
    fn oracle_exec_detects_only_not_found_causes_in_an_error_chain() {
        let stale = std::io::Error::from(std::io::ErrorKind::NotFound);
        let outage = std::io::Error::from(std::io::ErrorKind::PermissionDenied);

        assert!(error_chain_contains_not_found(&stale));
        assert!(!error_chain_contains_not_found(&outage));
        assert!(error_chain_contains_not_found(&OracleIcebergStaleObject {
            source: Box::new(std::io::Error::from(std::io::ErrorKind::NotFound)),
        }));
    }

    /// Rows written into one governed hot fixture for batch-shaping proofs.
    ///
    /// Large enough that a floor-shaped session batch size yields many batches
    /// and a maximum-shaped one yields a single batch, which is what separates
    /// "reads at the admitted size" from "reads at a fixed constant".
    const HOT_BATCH_FIXTURE_ROWS: i64 = 64;

    /// Writes one Parquet source of [`HOT_BATCH_FIXTURE_ROWS`] rows in a single
    /// row group, so batch counts depend only on the configured batch size.
    ///
    /// # Panics
    ///
    /// Panics when the fixture directory, file, or Parquet writer cannot be
    /// created.
    fn build_hot_batch_fixture() -> HotCausalFixture {
        let directory = tempfile::tempdir().expect("hot batch fixture directory");
        let path = directory.path().join("hot-batch.parquet");
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(
                (0..HOT_BATCH_FIXTURE_ROWS).collect::<Vec<_>>(),
            )) as ArrayRef],
        )
        .expect("hot batch fixture batch");
        let mut writer = parquet::arrow::ArrowWriter::try_new(
            File::create(&path).expect("hot batch fixture file"),
            Arc::clone(&schema),
            Some(fixture_writer_properties(&[])),
        )
        .expect("hot batch fixture writer");
        writer.write(&batch).expect("hot batch fixture write");
        writer.close().expect("hot batch fixture close");
        let bytes = bytes::Bytes::from(std::fs::read(&path).expect("hot batch fixture bytes"));
        HotCausalFixture {
            _directory: directory,
            path,
            schema,
            bytes,
        }
    }

    /// A warehouse object that vanished after the cut was chosen fails the
    /// scan with the typed stale marker, so the query can be retried against
    /// a fresh snapshot instead of failing as an outage.
    ///
    /// # Panics
    /// Panics when the scan yields a row or fails without the stale marker.
    #[tokio::test]
    async fn vanished_warehouse_object_fails_as_stale() {
        let root = tempfile::tempdir().expect("stale fixture root");
        let schema = Arc::new(Schema::new(vec![Field::new(
            "value",
            DataType::Int64,
            false,
        )]));
        let scan = fixture_hot_scan(
            root.path(),
            vec![split_file("vanished.parquet", 1024)],
            *FIXTURE_TENANT,
            &schema,
            &crate::resources::OracleSessionShape::for_test().config_options(),
        );
        let error = datafusion::physical_plan::common::collect(
            scan.execute(0, Arc::new(TaskContext::default()))
                .expect("stale fixture stream"),
        )
        .await
        .expect_err("a vanished object must not read");
        assert!(is_stale_iceberg_object_error(&error), "{error}");
    }

    /// Asserts admission changed no planning knob of the retained shape.
    ///
    /// Admission supplies a runtime, a memory pool, and the execution-time
    /// sort-merge reservation only, so target partitions, batch size, and
    /// hash-join preference stay exactly as planned.
    ///
    /// # Panics
    ///
    /// Panics when any of those three knobs differs between the two configs.
    fn assert_same_session_shape(
        planned: &datafusion::prelude::SessionConfig,
        executed: &datafusion::prelude::SessionConfig,
    ) {
        assert_eq!(executed.target_partitions(), planned.target_partitions());
        assert_eq!(executed.batch_size(), planned.batch_size());
        assert_eq!(
            executed.options().optimizer.prefer_hash_join,
            planned.options().optimizer.prefer_hash_join
        );
    }

    /// A whole retained root binds once and reads only its admitted task.
    ///
    /// Split out of [`retained_plan_uses_admitted_task_context_only`] to keep
    /// each half readable; it owns the sentinel planning runtime, the empty binding
    /// set, and the planning-versus-execution config equality.
    ///
    /// # Panics
    ///
    /// Panics when planning reserves memory, when a mismatched binding is
    /// accepted, when the admitted config drifts from the retained shape, or
    /// when either pool fails to return to zero.
    async fn assert_retained_root_binds_once() {
        // A whole retained root is planned on a sentinel planning runtime and
        // executed on a distinct admitted one. Planning must reach no row
        // source, and execution must charge the admitted pool alone.
        let tenant = wyrd_spec::DataTenantId::new_v7();
        let (provider, _live) = projection_closure_provider(tenant, None).await;

        let shape = crate::resources::OracleSessionShape::new(
            crate::scan_sizing::ORACLE_MIN_TARGET_PARTITIONS,
        );
        let lock = Arc::new(crate::oracle::bindings::OracleExecutionLock::new());
        let retained_config = shape.session_config().with_extension(Arc::clone(&lock));
        let planning_pool = crate::resources::bounded_memory_pool(1024 * 1024 * 1024);
        let planning_runtime = Arc::new(
            datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                .with_memory_pool(Arc::clone(&planning_pool))
                .build()
                .expect("sentinel planning runtime"),
        );
        let planning = datafusion::execution::context::SessionContext::new_with_state(
            datafusion::execution::session_state::SessionStateBuilder::new()
                .with_default_features()
                .with_config(retained_config.clone())
                .with_runtime_env(Arc::clone(&planning_runtime))
                .build(),
        );
        let root = provider
            .scan(&planning.state(), None, &[], None)
            .await
            .expect("retained root plans on the planning session");
        drop(planning);
        assert_eq!(
            planning_pool.reserved(),
            0,
            "planning opens no row source and reserves nothing"
        );

        let bindings = OracleExecutionBindings::new(OracleExecutionBindingInputs {
            grant: crate::oracle::bindings::OracleExecutionGrant::for_test(QueryClass::Interactive),
            live: None,
            degraded: Arc::default(),
        });
        assert!(lock.set(bindings).is_ok(), "a fresh lock binds once");

        let admitted_pool = crate::resources::bounded_memory_pool(1024 * 1024 * 1024);
        let admitted = datafusion::execution::context::SessionContext::new_with_state(
            datafusion::execution::session_state::SessionStateBuilder::new()
                .with_default_features()
                .with_config(retained_config.clone())
                .with_runtime_env(Arc::new(
                    datafusion::execution::runtime_env::RuntimeEnvBuilder::new()
                        .with_memory_pool(Arc::clone(&admitted_pool))
                        .build()
                        .expect("admitted query runtime"),
                ))
                .build(),
        );
        let task = admitted.task_ctx();

        assert_same_session_shape(&retained_config, task.session_config());

        let executed = datafusion::physical_plan::collect(Arc::clone(&root), Arc::clone(&task))
            .await
            .expect("the retained root executes on the admitted task");
        assert_eq!(
            executed
                .iter()
                .map(arrow::array::RecordBatch::num_rows)
                .sum::<usize>(),
            0,
            "the unpublished fixture table has no rows"
        );
        assert_eq!(planning_pool.reserved(), 0, "row IO never touches planning");
        assert_eq!(admitted_pool.reserved(), 0, "settlement returns every byte");

        // A freshly planned root with a governed live leaf, executed on a
        // session carrying no lock, refuses at the leaf rather than dialing.
        let (live_provider, _live) =
            projection_closure_provider(tenant, Some(one_live_route(tenant))).await;
        let unbound_session =
            datafusion::execution::context::SessionContext::new_with_config(shape.session_config());
        let unbound_root = live_provider
            .scan(&unbound_session.state(), None, &[], None)
            .await
            .expect("a second root plans");
        assert!(
            datafusion::physical_plan::collect(unbound_root, unbound_session.task_ctx())
                .await
                .is_err(),
            "an unbound session cannot execute a retained root"
        );
        drop(root);
    }

    /// Builds one pinned, snapshot-free Iceberg table over the closure fixture
    /// schema, backed entirely by in-memory storage.
    ///
    /// The table carries no snapshot, so no leaf in this fixture ever reaches
    /// object storage; it exists only to give `OracleTableProvider` the exact
    /// complete physical schema the projection closure is derived from.
    ///
    /// # Panics
    /// Panics if the fixture schema, metadata, or table cannot be constructed,
    /// which would mean the fixture no longer has the shape the owner asserts.
    pub(in crate::oracle) fn projection_fixture_table() -> iceberg::table::Table {
        use iceberg::spec::TableMetadataBuilder;
        use iceberg::spec::{
            FormatVersion, NestedField, PrimitiveType, Schema as IcebergSchema, SortOrder,
            Type as IcebergType, UnboundPartitionSpec,
        };
        use iceberg::{TableIdent, io::FileIO};

        let optional = |id: i32, name: &str, kind: PrimitiveType| {
            Arc::new(NestedField::optional(
                id,
                name,
                IcebergType::Primitive(kind),
            ))
        };
        let schema = IcebergSchema::builder()
            .with_fields(vec![
                optional(1, "unused_payload", PrimitiveType::String),
                optional(2, "duration_ms", PrimitiveType::Long),
                optional(3, "status_code", PrimitiveType::String),
                Arc::new(NestedField::required(
                    4,
                    FIXTURE_TIME_COLUMN,
                    IcebergType::Primitive(PrimitiveType::Timestamptz),
                )),
            ])
            .build()
            .expect("fixture Iceberg schema");
        let metadata = TableMetadataBuilder::new(
            schema,
            UnboundPartitionSpec::builder()
                .add_partition_field(
                    4,
                    format!("{FIXTURE_TIME_COLUMN}_hour"),
                    iceberg::spec::Transform::Hour,
                )
                .expect("fixture hour partition field")
                .build(),
            SortOrder::unsorted_order(),
            "memory:///projection-fixture".to_owned(),
            FormatVersion::V2,
            HashMap::new(),
        )
        .expect("fixture table metadata builder")
        .build()
        .expect("fixture table metadata")
        .metadata;
        iceberg::table::Table::builder()
            .file_io(FileIO::new_with_memory())
            .metadata(metadata)
            .identifier(TableIdent::from_strs(["traces", "spans"]).expect("fixture identifier"))
            .runtime(iceberg::Runtime::current())
            .build()
            .expect("pinned fixture table")
    }

    /// Returns every union child's field names, in child and field order.
    ///
    /// # Panics
    /// Panics if `plan` is not the `UnionExec` the fixture builds.
    fn union_child_column_names(plan: &Arc<dyn ExecutionPlan>) -> Vec<Vec<String>> {
        plan.downcast_ref::<UnionExec>()
            .expect("scan builds a union over its disjoint leaves")
            .children()
            .into_iter()
            .map(|child| {
                child
                    .schema()
                    .fields()
                    .iter()
                    .map(|field| field.name().clone())
                    .collect()
            })
            .collect()
    }

    /// Returns one plan's output field names in order.
    fn column_names(plan: &Arc<dyn ExecutionPlan>) -> Vec<String> {
        plan.schema()
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect()
    }

    /// Builds the pinned wide-table provider the closure owner scans.
    ///
    /// The table partitions hourly on [`FIXTURE_TIME_COLUMN`], as every
    /// Bifrost table partitions on its time column. The live batch carries the
    /// full four-column physical schema — `unused_payload`, `duration_ms`,
    /// `status_code`, and the time column — with one
    /// `STATUS_CODE_ERROR` row and one `STATUS_CODE_OK` row, read as `tenant`. Keeping fixture construction here leaves the owning test to
    /// assert only closure behavior.
    ///
    /// # Panics
    /// Panics if the authorization context, fixture batch, or provider cannot
    /// be constructed, since none of those are the behavior under test.
    async fn projection_closure_provider(
        tenant: wyrd_spec::DataTenantId,
        live_routes: Option<crate::oracle::live::LiveTableRoutes>,
    ) -> (OracleTableProvider, RecordBatch) {
        let principal = Principal::new(
            PrincipalId::new(uuid::Uuid::now_v7()),
            wyrd_runtime::PrincipalKind::User,
            tenant,
            PermissionSet::default(),
        );
        let context = AuthorizedQueryContext::try_new(
            principal,
            tenant,
            RequestId::now_v7(),
            None,
            AuthMethod::Internal,
            wyrd_runtime::Permission::bifrost_query_read(),
        )
        .expect("query context");
        let live_schema = Arc::new(Schema::new(vec![
            Field::new("unused_payload", DataType::Utf8, true),
            Field::new("duration_ms", DataType::Int64, true),
            Field::new("status_code", DataType::Utf8, true),
            Field::new(
                FIXTURE_TIME_COLUMN,
                DataType::Timestamp(TimeUnit::Microsecond, Some("+00:00".into())),
                false,
            ),
        ]));
        let live = RecordBatch::try_new(
            Arc::clone(&live_schema),
            vec![
                Arc::new(StringArray::from(vec!["wide-a", "wide-b"])) as ArrayRef,
                Arc::new(Int64Array::from(vec![41_i64, 97_i64])) as ArrayRef,
                Arc::new(StringArray::from(vec![
                    "STATUS_CODE_ERROR",
                    "STATUS_CODE_OK",
                ])) as ArrayRef,
                Arc::new(
                    TimestampMicrosecondArray::from(vec![1_700_000_000_000_000_i64; 2])
                        .with_timezone("+00:00"),
                ) as ArrayRef,
            ],
        )
        .expect("live fixture batch");
        let provider = OracleTableProvider::try_new(OracleTableInputs {
            table: projection_fixture_table(),
            cached_snapshot: None,
            objects: fixture_objects(),
            hot_files: Vec::new(),
            context,
            table_name: "bifrost.traces.spans".to_owned(),
            live: live_routes,
        })
        .await
        .expect("pinned fixture provider");
        (provider, live)
    }

    /// Builds one live Scribe route over the closure fixture's table.
    ///
    /// The route is only planned, never dialed: the closure owner substitutes
    /// the live leaf with the fixture rows before execution.
    ///
    /// # Panics
    ///
    /// Panics if the fixed hour boundary is rejected, which is a fixture bug.
    pub(in crate::oracle) fn one_live_route(tenant: DataTenantId) -> LiveTableRoutes {
        let binding = wyrd_spec::vala::api::TenantTableBinding {
            tenant_id: tenant,
            namespace: "traces".to_owned(),
            table: "spans".to_owned(),
        };
        LiveTableRoutes {
            captures: crate::oracle::live::LiveCaptures::none_for_test(binding.clone()),
            binding,
            routes: vec![crate::oracle::live::LiveScribeRoute {
                node_id: wyrd_spec::vala::api::NodeId::new(uuid::Uuid::now_v7()),
                writer_epoch: 1,
                endpoint: "https://scribe.internal".to_owned(),
                time_partition: wyrd_spec::vala::api::TimePartitionWire::new(
                    wyrd_spec::vala::api::TimeGranularityWire::Hour,
                    chrono::DateTime::from_timestamp_micros(1_787_493_600_000_000)
                        .expect("instant"),
                )
                .expect("hour boundary"),
                bytes: 0,
                capture_id: uuid::Uuid::nil(),
            }],
        }
    }

    /// One leader-owned closure governs every leaf, the placeholder, and the
    /// result.
    ///
    /// This is the production Interactive leader path for
    /// `SELECT duration_ms FROM ... WHERE status_code = 'STATUS_CODE_ERROR'`.
    /// The scan is asked for the output column and the predicate column,
    /// `[duration_ms, status_code]`; it applies no predicate itself, which
    /// `DataFusion`'s pushdown places later. `unused_payload` is requested by
    /// nobody and must not appear in any leaf; the provider returns every row.
    ///
    /// # Panics
    /// Panics if provider construction, scan planning, or execution violates
    /// the closure contract this owner pins.
    /// A batch is projected to the pinned schema by name whether its fields
    /// already sit at their pinned positions or not.
    ///
    /// The positional match is taken only when the field at a position has
    /// the pinned name; a reordered batch falls back to the name lookup, and a
    /// missing field is still refused.
    ///
    /// # Panics
    ///
    /// Panics if a fixture batch cannot be built or a projection picks a
    /// column other than the one its name names.
    #[test]
    fn project_batch_matches_positions_then_names() {
        let pinned = Arc::new(Schema::new(vec![
            Field::new("duration_ms", DataType::Int64, true),
            Field::new("status_code", DataType::Utf8, true),
        ]));
        let durations = Arc::new(Int64Array::from(vec![41_i64])) as ArrayRef;
        let statuses = Arc::new(StringArray::from(vec!["STATUS_CODE_OK"])) as ArrayRef;
        let ordered = RecordBatch::try_new(
            Arc::clone(&pinned),
            vec![Arc::clone(&durations), Arc::clone(&statuses)],
        )
        .expect("ordered batch");
        let reordered = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("status_code", DataType::Utf8, true),
                Field::new("duration_ms", DataType::Int64, true),
            ])),
            vec![Arc::clone(&statuses), Arc::clone(&durations)],
        )
        .expect("reordered batch");
        for batch in [&ordered, &reordered] {
            let projected = project_batch(batch, Arc::clone(&pinned)).expect("projects");
            assert_eq!(projected.schema(), pinned);
            assert!(Arc::ptr_eq(projected.column(0), &durations));
            assert!(Arc::ptr_eq(projected.column(1), &statuses));
        }
        let missing = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "duration_ms",
                DataType::Int64,
                true,
            )])),
            vec![durations],
        )
        .expect("narrow batch");
        assert!(project_batch(&missing, pinned).is_err());
    }

    /// Sizing and the physical scan share one file plan per pushed filters.
    ///
    /// A second plan under the same filters returns the memoized plan rather
    /// than listing, pruning, and looking footers up again; different filters
    /// plan afresh and replace it.
    ///
    /// # Panics
    ///
    /// Panics if the fixture provider cannot plan its files or the memo is
    /// not reused exactly when the filters match.
    #[tokio::test]
    async fn planned_files_are_reused_for_the_same_pushed_filters() {
        use datafusion::execution::context::SessionContext;
        use datafusion::logical_expr::{col, lit};

        let (provider, _) = projection_closure_provider(DataTenantId::new_v7(), None).await;
        let session = SessionContext::new_with_config(
            crate::resources::OracleSessionShape::for_test().session_config(),
        )
        .state();
        let error = [col("status_code").eq(lit("STATUS_CODE_ERROR"))];
        let first = provider
            .planned_files(&session, &error)
            .await
            .expect("first plan");
        let again = provider
            .planned_files(&session, &error)
            .await
            .expect("same filters plan");
        assert!(Arc::ptr_eq(&first, &again));
        let ok = [col("status_code").eq(lit("STATUS_CODE_OK"))];
        let other = provider
            .planned_files(&session, &ok)
            .await
            .expect("other filters plan");
        assert!(!Arc::ptr_eq(&first, &other));
    }

    #[tokio::test]
    async fn projected_leaf_union_outputs_the_requested_closure() {
        use datafusion::execution::context::SessionContext;
        use datafusion::logical_expr::{col, lit};
        use datafusion::physical_plan::collect;

        let tenant = wyrd_spec::DataTenantId::new_v7();
        let (provider, live) =
            projection_closure_provider(tenant, Some(one_live_route(tenant))).await;

        let public = provider.schema();
        let projection = vec![
            public.index_of("duration_ms").expect("public duration_ms"),
            public.index_of("status_code").expect("public status_code"),
        ];
        let predicate = col("status_code").eq(lit("STATUS_CODE_ERROR"));
        let session = SessionContext::new_with_config(
            crate::resources::OracleSessionShape::for_test().session_config(),
        )
        .state();
        let plan = provider
            .scan(&session, Some(&projection), &[predicate], None)
            .await
            .expect("closure scan plans");

        // The requested columns are the closure, so the source union is the
        // scan itself, with no projection above it.
        let union = Arc::clone(&plan);
        assert!(union.downcast_ref::<UnionExec>().is_some());
        let closure = vec!["duration_ms".to_string(), "status_code".to_string()];
        assert_eq!(column_names(&union), closure);

        // Every union child — the published Iceberg leaf and the live Scribe
        // leaf alike — exposes exactly the closure, in closure order.
        let children = union_child_column_names(&union);
        assert_eq!(children.len(), 2, "published and live leaves both planned");
        for child in &children {
            assert_eq!(child, &closure);
        }

        // One ERROR row and one OK row in, both out. The
        // live leaf's peer stream is substituted by its rows, projected onto
        // the same closure the leaf planned.
        let plan = plan
            .transform_up(|node| {
                if node
                    .downcast_ref::<super::super::live::LiveScribeExec>()
                    .is_none()
                {
                    return Ok(datafusion::common::tree_node::Transformed::no(node));
                }
                OracleTableProvider::projected_memory_source(
                    std::slice::from_ref(&live),
                    &node.schema(),
                )
                .map(datafusion::common::tree_node::Transformed::yes)
            })
            .expect("live leaf substitutes")
            .data;
        let rows = collect(
            plan,
            crate::oracle::bindings::bind_test_session(
                crate::resources::OracleSessionShape::for_test().session_config(),
                crate::resources::bounded_memory_pool(64 * 1024 * 1024),
                crate::oracle::bindings::OracleExecutionGrant::for_test(QueryClass::Interactive),
            ),
        )
        .await
        .expect("closure plan executes");
        let durations = rows
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .expect("result preserves duration_ms as Int64")
                    .iter()
                    .flatten()
            })
            .collect::<Vec<_>>();
        assert_eq!(durations, vec![41_i64, 97_i64]);
    }

    /// The physical root type alone decides the admitted query class.
    ///
    /// Revision 6 removed every pre-planning classifier: a normal `DataFusion`
    /// root is Interactive, and only the exact `DistributedExec` root the
    /// pinned distributed planner returns is Analytical. Both roots asserted
    /// here come from real planning — the ordinary one from `DataFusion`'s own
    /// planner and the distributed one from the pinned planner — so the
    /// assertion covers exactly the value production derives its class from.
    /// Cut, attempt, build-count, terminal, and ownership behavior belong to
    /// the public routing journey and are deliberately absent here.
    ///
    /// # Panics
    ///
    /// Panics when either statement cannot be lowered, or when the pinned
    /// planner returns no `DistributedExec` root for the grouped fixture.
    #[tokio::test]
    async fn physical_root_alone_selects_query_class() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("key", DataType::Int64, false),
            Field::new("value", DataType::Int64, false),
        ]));
        let batch = |offset: i64| {
            RecordBatch::try_new(
                Arc::clone(&schema),
                vec![
                    Arc::new(Int64Array::from(vec![offset, offset + 1])) as ArrayRef,
                    Arc::new(Int64Array::from(vec![offset * 10, offset * 20])) as ArrayRef,
                ],
            )
            .expect("root-class fixture batch")
        };
        let partitions = vec![vec![batch(0)], vec![batch(2)]];

        let ordinary = datafusion::prelude::SessionContext::new();
        ordinary
            .register_table(
                "rows",
                Arc::new(
                    datafusion::datasource::MemTable::try_new(
                        Arc::clone(&schema),
                        partitions.clone(),
                    )
                    .expect("ordinary fixture provider"),
                ),
            )
            .expect("register ordinary fixture");
        let ordinary_root = ordinary
            .sql("SELECT key, sum(value) FROM rows GROUP BY key")
            .await
            .expect("lower ordinary statement")
            .create_physical_plan()
            .await
            .expect("build ordinary physical root");
        assert!(
            ordinary_root
                .downcast_ref::<datafusion_distributed::DistributedExec>()
                .is_none(),
            "the ordinary planner must not return a distributed root"
        );
        assert_eq!(
            query_class_for_root(ordinary_root.as_ref()),
            QueryClass::Interactive
        );

        let mut config = crate::resources::OracleSessionShape::for_test().session_config();
        datafusion_distributed::DistributedExt::set_distributed_worker_resolver(
            &mut config,
            RootClassWorkers,
        );
        datafusion_distributed::DistributedExt::set_distributed_desired_task_count_handler(
            &mut config,
            RootClassTaskCount,
        );
        let state = <datafusion::execution::session_state::SessionStateBuilder as datafusion_distributed::SessionStateBuilderExt>::with_distributed_planner(
            datafusion::execution::session_state::SessionStateBuilder::new()
                .with_default_features()
                .with_config(config),
        )
        .build();
        let distributed = datafusion::prelude::SessionContext::new_with_state(state);
        distributed
            .register_table(
                "rows",
                Arc::new(
                    datafusion::datasource::MemTable::try_new(Arc::clone(&schema), partitions)
                        .expect("distributed fixture provider"),
                ),
            )
            .expect("register distributed fixture");
        let distributed_root = distributed
            .sql("SELECT key, sum(value) FROM rows GROUP BY key")
            .await
            .expect("lower distributed statement")
            .create_physical_plan()
            .await
            .expect("build distributed physical root");
        assert!(
            distributed_root
                .downcast_ref::<datafusion_distributed::DistributedExec>()
                .is_some(),
            "the pinned planner must return a distributed root for the grouped fixture"
        );
        assert_eq!(
            query_class_for_root(distributed_root.as_ref()),
            QueryClass::Analytical
        );

        // A distributed subtree that is not the exact root stays Interactive:
        // the class is read from the root alone, never from the tree beneath it.
        let wrapped: Arc<dyn ExecutionPlan> = Arc::new(
            datafusion::physical_plan::coalesce_partitions::CoalescePartitionsExec::new(
                Arc::clone(&distributed_root),
            ),
        );
        assert_eq!(
            query_class_for_root(wrapped.as_ref()),
            QueryClass::Interactive
        );
    }

    /// Scan stats count each planned file once, distributed or not.
    ///
    /// Two Parquet files are planned as a plain scan by `DataFusion`'s own
    /// planner and as a GROUP BY by the pinned distributed planner, which
    /// byte-splits them into per-task ranges. Both counts must equal the two
    /// files: neither a split nor a network boundary, which returns its stage
    /// plan as a child, may count one file twice. The distributed root
    /// retains no local metric set: its bytes and pruning come only from the
    /// followers' aggregate.
    ///
    /// # Panics
    ///
    /// Panics when a fixture file cannot be written, either statement cannot
    /// be planned, or the pinned planner returns no `DistributedExec` root.
    #[tokio::test]
    async fn distributed_scan_stats_count_each_file_once() {
        let directory = tempfile::tempdir().expect("range fixture directory");
        let schema: SchemaRef =
            Arc::new(Schema::new(vec![Field::new("key", DataType::Int64, false)]));
        write_split_fixture(&directory.path().join("a.parquet"), &schema, &[1, 2]);
        write_split_fixture(&directory.path().join("b.parquet"), &schema, &[2, 3]);
        let location = directory.path().to_str().expect("utf-8 fixture path");
        let mut config = crate::resources::OracleSessionShape::for_test().session_config();

        let ordinary = datafusion::prelude::SessionContext::new_with_config(config.clone());
        ordinary
            .register_parquet(
                "rows",
                location,
                datafusion::prelude::ParquetReadOptions::default(),
            )
            .await
            .expect("register ordinary fixture");
        let plain = ordinary
            .sql("SELECT key FROM rows")
            .await
            .expect("lower plain scan")
            .create_physical_plan()
            .await
            .expect("build plain scan");

        datafusion_distributed::DistributedExt::set_distributed_worker_resolver(
            &mut config,
            RootClassWorkers,
        );
        datafusion_distributed::DistributedExt::set_distributed_desired_task_count_handler(
            &mut config,
            RootClassTaskCount,
        );
        let state = <datafusion::execution::session_state::SessionStateBuilder as datafusion_distributed::SessionStateBuilderExt>::with_distributed_planner(
            datafusion::execution::session_state::SessionStateBuilder::new()
                .with_default_features()
                .with_config(config),
        )
        .build();
        let distributed = datafusion::prelude::SessionContext::new_with_state(state);
        distributed
            .register_parquet(
                "rows",
                location,
                datafusion::prelude::ParquetReadOptions::default(),
            )
            .await
            .expect("register distributed fixture");
        let grouped = distributed
            .sql("SELECT key, count(*) FROM rows GROUP BY key")
            .await
            .expect("lower grouped scan")
            .create_physical_plan()
            .await
            .expect("build grouped scan");
        assert_eq!(
            query_class_for_root(grouped.as_ref()),
            QueryClass::Analytical
        );

        let plain = OracleQueryScanStats::from_plan(plain.as_ref());
        let grouped = OracleQueryScanStats::from_plan(grouped.as_ref());
        assert_eq!(plain.files_scanned, 2);
        assert_eq!(grouped.files_scanned, 2);
        assert_eq!(plain.physical_metrics.len(), 1);
        assert!(grouped.physical_metrics.is_empty());
    }

    /// Forces every leaf stage of the root-class fixture onto two tasks.
    ///
    /// The pinned planner elides a boundary it judges unnecessary, and a two-row
    /// in-memory table is always judged unnecessary. Oracle's production planner
    /// answers this same handler from the frozen cut rather than from scanned
    /// bytes, so answering it here plans the shape production plans instead of
    /// forcing an outcome the planner would otherwise refuse.
    #[derive(Debug)]
    struct RootClassTaskCount;

    #[async_trait::async_trait]
    impl datafusion_distributed::DesiredTaskCountHandler for RootClassTaskCount {
        /// Requests two tasks for every leaf node and defers on inner nodes.
        ///
        /// # Errors
        ///
        /// Never fails: the count is a constant.
        async fn handle(
            &self,
            ev: datafusion_distributed::DesiredTaskCountEvent<'_>,
        ) -> Option<DataFusionResult<datafusion_distributed::DesiredTaskCountEventResponse>>
        {
            if ev.plan.children().is_empty() {
                Some(Ok(
                    datafusion_distributed::DesiredTaskCountEventResponse::desired(2),
                ))
            } else {
                None
            }
        }
    }

    /// Frozen worker set the root-class fixture plans its distributed root over.
    #[derive(Debug)]
    struct RootClassWorkers;

    impl datafusion_distributed::WorkerResolver for RootClassWorkers {
        /// Returns two fixed peers so the pinned planner may form a real stage.
        ///
        /// # Errors
        ///
        /// Never fails: both URLs are constant and already valid.
        fn get_urls(&self) -> DataFusionResult<Vec<url::Url>> {
            Ok(vec![
                url::Url::parse("http://worker-0.invalid:50051").expect("fixture worker URL"),
                url::Url::parse("http://worker-1.invalid:50051").expect("fixture worker URL"),
            ])
        }
    }

    /// Container bounds on a nanosecond time column are injected as
    /// nanosecond scalars spanning the whole microsecond interval.
    ///
    /// # Panics
    ///
    /// Panics when the injected bounds are not the widened nanosecond
    /// interval in the column's own zone.
    #[test]
    fn nanosecond_time_bounds_cover_the_microsecond_interval() {
        use datafusion::scalar::ScalarValue;
        let zone: Option<Arc<str>> = Some("+00:00".into());
        let schema = Schema::new(vec![arrow::datatypes::Field::new(
            FIXTURE_TIME_COLUMN,
            DataType::Timestamp(TimeUnit::Nanosecond, zone.clone()),
            false,
        )]);
        let mut statistics = Statistics::new_unknown(&schema);
        set_time_bounds(&mut statistics, &schema, FIXTURE_TIME_COLUMN, 1, 2);
        let column = &statistics.column_statistics[0];
        assert_eq!(
            column.min_value,
            Precision::Exact(ScalarValue::TimestampNanosecond(Some(1_000), zone.clone()))
        );
        assert_eq!(
            column.max_value,
            Precision::Exact(ScalarValue::TimestampNanosecond(Some(2_999), zone))
        );
    }

    /// An object reader over fixed bytes that records every range batch it
    /// is asked for.
    struct RecordingReader {
        /// The object's bytes.
        data: Bytes,
        /// Each batch of ranges read, in call order.
        reads: Arc<std::sync::Mutex<Vec<Vec<Range<u64>>>>>,
    }

    impl RecordingReader {
        /// Records `ranges` and returns their bytes.
        ///
        /// # Panics
        ///
        /// Panics if the record's lock is poisoned or a range is outside the data.
        fn read(&self, ranges: Vec<Range<u64>>) -> Vec<Bytes> {
            let bytes = ranges
                .iter()
                .map(|range| {
                    self.data.slice(
                        usize::try_from(range.start).expect("in range")
                            ..usize::try_from(range.end).expect("in range"),
                    )
                })
                .collect();
            self.reads.lock().expect("unpoisoned").push(ranges);
            bytes
        }
    }

    impl AsyncFileReader for RecordingReader {
        /// Reads one recorded range.
        ///
        /// # Errors
        ///
        /// Never fails.
        fn get_bytes(
            &mut self,
            range: Range<u64>,
        ) -> BoxFuture<'_, parquet::errors::Result<Bytes>> {
            let mut bytes = self.read(vec![range]);
            futures_util::future::ready(Ok(bytes.remove(0))).boxed()
        }

        /// Reads one recorded batch of ranges.
        ///
        /// # Errors
        ///
        /// Never fails.
        fn get_byte_ranges(
            &mut self,
            ranges: Vec<Range<u64>>,
        ) -> BoxFuture<'_, parquet::errors::Result<Vec<Bytes>>> {
            futures_util::future::ready(Ok(self.read(ranges))).boxed()
        }

        /// Has no footer.
        ///
        /// # Errors
        ///
        /// Always fails.
        fn get_metadata<'a>(
            &'a mut self,
            _options: Option<&'a ArrowReaderOptions>,
        ) -> BoxFuture<'a, parquet::errors::Result<Arc<ParquetMetaData>>> {
            futures_util::future::ready(Err(ParquetError::General("no footer".to_owned()))).boxed()
        }
    }

    /// Proves a warehouse reader serves cached ranges without a store read,
    /// reads only the uncached ones of a batch together, and returns every
    /// range's bytes in request order.
    ///
    /// # Panics
    ///
    /// Panics when a cached range reaches the store, an uncached one does
    /// not, or a range's bytes differ from the object's.
    #[tokio::test]
    async fn warehouse_reads_serve_cached_ranges_and_read_only_the_rest() {
        let data = Bytes::from_static(b"0123456789abcdef");
        let path = object_store::path::Path::from("tenant/spans/a.parquet");
        let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
        store
            .put(&path, data.clone().into())
            .await
            .expect("the object is stored");
        let cache = Arc::new(RangeCache::new(
            1 << 20,
            crate::resources::OracleResources::for_test().metadata(),
        ));
        let reads = Arc::new(std::sync::Mutex::new(Vec::new()));
        let reader = |scanned: &Count| TenantParquetReader {
            inner: Box::new(RecordingReader {
                data: data.clone(),
                reads: Arc::clone(&reads),
            }),
            tenant: DataTenantId::new_v7(),
            ranges: Some(CachedRanges {
                cache: Arc::clone(&cache),
                store: Arc::clone(&store),
                path: path.clone(),
                scanned: scanned.clone(),
                present: false,
            }),
        };
        let scanned = Count::new();
        let mut first = reader(&scanned);
        let read = first
            .get_byte_ranges(vec![0..4, 8..12])
            .await
            .expect("the first read succeeds");
        assert_eq!(read, [data.slice(0..4), data.slice(8..12)]);
        let read = first
            .get_byte_ranges(vec![0..4, 4..8, 8..12])
            .await
            .expect("the second read succeeds");
        assert_eq!(
            read,
            [data.slice(0..4), data.slice(4..8), data.slice(8..12)]
        );
        assert_eq!(
            first.get_bytes(4..8).await.expect("a cached read succeeds"),
            data.slice(4..8)
        );
        assert_eq!(
            *reads.lock().expect("unpoisoned"),
            [vec![0..4, 8..12], std::iter::once(4..8).collect()],
            "only uncached ranges reach the store"
        );
        assert_eq!(scanned.value(), 12, "cache hits count as scanned bytes");

        store.delete(&path).await.expect("the object is removed");
        let error = reader(&Count::new())
            .get_bytes(0..4)
            .await
            .expect_err("a vanished object is not answered from the cache");
        assert!(
            matches!(&error, ParquetError::External(source) if source.is::<OracleIcebergStaleObject>()),
            "a vanished object fails as stale: {error}"
        );
    }

    /// `vortex_scan_concurrency` returns `1` whenever DataFusion's byte-range
    /// repartitioning already fans out across `effective_partitions` (avoiding
    /// 2×–4× pipeline over-subscription on compacted files), and enables
    /// bounded intra-file concurrency only when files stay unsplit below
    /// `repartition_file_min_size` without oversubscribing `effective_partitions`.
    ///
    /// # Panics
    ///
    /// Panics if any concurrency expectation fails.
    #[test]
    fn vortex_scan_concurrency_avoids_oversubscription_on_repartitioned_scans() {
        let make_files = |count: usize, size_bytes: usize| -> Vec<HotFileSource> {
            (0..count)
                .map(|idx| HotFileSource {
                    location: format!("tenant/hits/part-{idx}.vortex"),
                    size_bytes,
                    row_count: None,
                    event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                        crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                    ),
                })
                .collect()
        };
        let min_split = 10 * 1024 * 1024; // DataFusion default 10 MiB

        // 7 compacted 2 GiB files on 16 cores: FileScanConfig::repartitioned
        // already splits into 16 partitions, so intra-file concurrency must be 1.
        let compacted_7 = make_files(7, 2 * 1024 * 1024 * 1024);
        assert_eq!(vortex_scan_concurrency(&compacted_7, 16, min_split), 1);

        // Single 2 GiB file on 16 cores: also split across 16 partitions.
        let single_2gib = make_files(1, 2 * 1024 * 1024 * 1024);
        assert_eq!(vortex_scan_concurrency(&single_2gib, 16, min_split), 1);

        // Many small files >= effective_partitions: already 1:1 with partitions.
        let many_small = make_files(16, 256 * 1024);
        assert_eq!(vortex_scan_concurrency(&many_small, 16, min_split), 1);

        // Single small file with 1 effective partition: 1.
        let single_small = make_files(1, 256 * 1024);
        assert_eq!(vortex_scan_concurrency(&single_small, 1, min_split), 1);

        // Below repartition_file_min_size with more effective partitions than
        // files: DataFusion keeps 1 partition per file, so bounded intra-file
        // concurrency (1..=4) fills unused cores without oversubscribing.
        assert_eq!(vortex_scan_concurrency(&single_small, 4, min_split), 4);
        let two_small = make_files(2, 256 * 1024);
        assert_eq!(vortex_scan_concurrency(&two_small, 4, min_split), 2);
        // 3 small files on 4 effective partitions: 4 / 3 == 1, avoiding 6
        // oversubscribed pipelines.
        let three_small = make_files(3, 256 * 1024);
        assert_eq!(vortex_scan_concurrency(&three_small, 4, min_split), 1);
        assert_eq!(vortex_scan_concurrency(&[], 16, min_split), 1);
    }

    /// `should_admit_range_cache_writes` gates `RangeCache` admission on
    /// projected compressed segment bytes and admits selective filtered scans
    /// whose filter-referenced columns fit within `cache_limit_bytes`.
    ///
    /// # Panics
    ///
    /// Panics if any `RangeCache` write-gate assertion fails.
    #[test]
    fn should_admit_range_cache_writes_respects_projected_and_filter_column_budgets() {
        let limit_4gib = 4 * 1024 * 1024 * 1024;
        assert!(should_admit_range_cache_writes(0, None, limit_4gib));
        assert!(should_admit_range_cache_writes(
            2 * 1024 * 1024 * 1024,
            None,
            limit_4gib
        ));
        assert!(should_admit_range_cache_writes(
            limit_4gib, None, limit_4gib
        ));
        // Unfiltered scan exceeding limit is rejected.
        assert!(!should_admit_range_cache_writes(
            limit_4gib + 1,
            None,
            limit_4gib
        ));
        // Filtered scan whose total projected bytes exceed limit, but whose
        // filter-referenced columns fit within limit, is admitted.
        assert!(should_admit_range_cache_writes(
            limit_4gib + 1,
            Some(limit_4gib / 4),
            limit_4gib
        ));
        assert!(should_admit_range_cache_writes(
            limit_4gib * 2,
            Some(limit_4gib),
            limit_4gib
        ));
        // Filtered scan whose filter-referenced columns also exceed limit is rejected.
        assert!(!should_admit_range_cache_writes(
            limit_4gib * 2,
            Some(limit_4gib + 1),
            limit_4gib
        ));

        // Constant predicate with no column references produces None so it
        // never bypasses the unfiltered ceiling.
        let schema = Schema::new(vec![
            arrow::datatypes::Field::new("Title", arrow::datatypes::DataType::Utf8, false),
            arrow::datatypes::Field::new("URL", arrow::datatypes::DataType::Utf8, false),
        ]);
        assert!(filter_referenced_schema(&[], &schema, &schema).is_none());
        assert!(filter_referenced_schema(&[lit(true)], &schema, &schema).is_none());
        let filter_schema = filter_referenced_schema(
            &[datafusion::prelude::ident("Title").eq(lit("abc"))],
            &schema,
            &schema,
        )
        .expect("column-referencing filter must yield a filter schema");
        assert_eq!(filter_schema.fields().len(), 1);
        assert_eq!(filter_schema.field(0).name(), "Title");
    }

    /// Computes aggregate plan statistics using `StatisticsContext::compute`.
    ///
    /// # Panics
    ///
    /// Panics if `StatisticsContext::compute` returns an error for `plan`.
    fn plan_stats(plan: &Arc<dyn ExecutionPlan>) -> Arc<Statistics> {
        datafusion::physical_plan::StatisticsContext::default()
            .compute(
                plan.as_ref(),
                &datafusion::physical_plan::StatisticsArgs::default(),
            )
            .expect("plan statistics")
    }

    /// Builds a `LoggedStore`-backed `BifrostIcebergStorage` with optional
    /// metadata cache and writes `batches` as sealed immutable Vortex objects
    /// for `file_tenants`, returning `(tempdir, storage, read_log, cached_snapshot)`.
    ///
    /// # Panics
    ///
    /// Panics if the temporary directory cannot be created, `BifrostStorage`
    /// is not uniquely owned, any sealed Vortex object cannot be written, or
    /// batch sizes overflow `u64`.
    fn exact_stats_fixture(
        with_metadata_cache: bool,
        batches: &[(DataTenantId, RecordBatch)],
    ) -> (
        tempfile::TempDir,
        Arc<BifrostIcebergStorage>,
        Arc<super::super::vortex_scan::tests::ReadLog>,
        Arc<crate::catalog::CachedPinnedSnapshot>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root_url = format!("file://{}", dir.path().display());
        let log = Arc::new(super::super::vortex_scan::tests::ReadLog::default());
        let log_for_store = Arc::clone(&log);
        let storage = crate::storage::BifrostStorage::for_test(dir.path(), with_metadata_cache);
        let storage = Arc::into_inner(storage)
            .expect("unique test storage")
            .with_objects_for_test(|inner| {
                Arc::new(super::super::vortex_scan::tests::LoggedStore {
                    inner,
                    log: log_for_store,
                })
            });
        let objects = Arc::new(BifrostIcebergStorage::new(Arc::new(storage), &root_url));

        let mut data_files = Vec::with_capacity(batches.len());
        let rel_dir = dir.path().join("tenant/spans");
        std::fs::create_dir_all(&rel_dir).expect("create tenant dir");
        for (idx, (file_tenant, batch)) in batches.iter().enumerate() {
            let bytes = crate::vortex::tests::write_sealed(batch, &[], *file_tenant);
            let rel = format!("tenant/spans/part-{idx}.vortex");
            let location = format!("{root_url}/{rel}");
            let len = bytes.len();
            std::fs::write(dir.path().join(&rel), &bytes).expect("write sealed vortex object");
            data_files.push(crate::catalog::CachedSnapshotDataFile {
                data_file_path: location,
                file_size_in_bytes: u64::try_from(len).expect("size fits u64"),
                record_count: u64::try_from(batch.num_rows()).expect("rows fit u64"),
                lower_bounds: HashMap::new(),
                upper_bounds: HashMap::new(),
                null_value_counts: HashMap::new(),
                nan_value_counts: HashMap::new(),
            });
        }
        let mut snapshot = crate::catalog::CachedPinnedSnapshot::empty_for_test();
        snapshot.data_files = data_files;
        (dir, objects, log, Arc::new(snapshot))
    }

    /// Builds an [`AuthorizedQueryContext`] for `tenant`.
    ///
    /// # Panics
    ///
    /// Panics if constructing the internal test [`AuthorizedQueryContext`]
    /// fails.
    fn exact_stats_context(tenant: DataTenantId) -> AuthorizedQueryContext {
        let principal = Principal::new(
            PrincipalId::new(uuid::Uuid::now_v7()),
            wyrd_runtime::PrincipalKind::User,
            tenant,
            PermissionSet::default(),
        );
        AuthorizedQueryContext::try_new(
            principal,
            tenant,
            RequestId::now_v7(),
            None,
            AuthMethod::Internal,
            wyrd_runtime::Permission::bifrost_query_read(),
        )
        .expect("query context")
    }

    /// Builds a projection-fixture `RecordBatch` with explicit `duration_ms`
    /// (nullable) and `event_time` values.
    ///
    /// # Panics
    ///
    /// Panics if `durations` and `times` have different lengths or fail Arrow
    /// `RecordBatch` validation against `schema`.
    fn exact_stats_batch(
        schema: &SchemaRef,
        durations: &[Option<i64>],
        times: &[i64],
    ) -> RecordBatch {
        let n = durations.len();
        let payloads: Vec<&str> = (0..n).map(|_| "payload").collect();
        let statuses: Vec<&str> = (0..n).map(|_| "STATUS_CODE_OK").collect();
        RecordBatch::try_new(
            Arc::clone(schema),
            vec![
                Arc::new(StringArray::from(payloads)) as ArrayRef,
                Arc::new(Int64Array::from(durations.to_vec())) as ArrayRef,
                Arc::new(StringArray::from(statuses)) as ArrayRef,
                Arc::new(TimestampMicrosecondArray::from(times.to_vec()).with_timezone("+00:00"))
                    as ArrayRef,
            ],
        )
        .expect("fixture batch")
    }

    /// Unfiltered published-only Vortex scans with validated cached footers
    /// expose `Precision::Exact` `num_rows`, `null_count`, `min_value`, and
    /// `max_value`, allowing DataFusion's `AggregateStatistics` optimizer to
    /// answer `COUNT(*)`, `COUNT(col)`, `MIN(col)`, and `MAX(col)` directly
    /// from cached footers with zero data-segment reads.
    ///
    /// # Panics
    ///
    /// Panics if statistics are not exact, the optimized physical plan still
    /// contains a `DataSourceExec`, any store read occurs after footer
    /// warming, or any aggregate result is wrong.
    #[tokio::test]
    async fn exact_vortex_statistics_answers_count_min_max_from_cached_footers_with_zero_data_reads()
     {
        use datafusion::physical_plan::collect;
        use datafusion::scalar::ScalarValue;

        let tenant = DataTenantId::new_v7();
        let table = projection_fixture_table();
        let iceberg_provider = IcebergStaticTableProvider::try_new_from_table(table.clone())
            .await
            .expect("iceberg provider");
        let write_schema = iceberg_provider.schema();

        // File 1: 3 rows with [Some(10), None, Some(50)]
        let batch1 = exact_stats_batch(
            &write_schema,
            &[Some(10), None, Some(50)],
            &[
                1_700_000_000_000_000,
                1_700_000_001_000_000,
                1_700_000_002_000_000,
            ],
        );
        // File 2: 2 rows, one all-null-ish and one high value [None, Some(90)]
        let batch2 = exact_stats_batch(
            &write_schema,
            &[None, Some(90)],
            &[1_700_000_003_000_000, 1_700_000_004_000_000],
        );
        // File 3: 2 rows with all-null duration_ms [None, None]
        let batch3 = exact_stats_batch(
            &write_schema,
            &[None, None],
            &[1_700_000_005_000_000, 1_700_000_006_000_000],
        );

        let (_dir, objects, log, snapshot) = exact_stats_fixture(
            true,
            &[(tenant, batch1), (tenant, batch2), (tenant, batch3)],
        );
        let provider = Arc::new(
            OracleTableProvider::try_new(OracleTableInputs {
                table,
                cached_snapshot: Some(snapshot),
                objects,
                hot_files: Vec::new(),
                context: exact_stats_context(tenant),
                table_name: "bifrost.traces.spans".to_owned(),
                live: None,
            })
            .await
            .expect("oracle provider"),
        );

        let ctx = datafusion::prelude::SessionContext::new_with_config(
            crate::resources::OracleSessionShape::for_test().session_config(),
        );
        ctx.register_table("spans", Arc::clone(&provider) as Arc<dyn TableProvider>)
            .expect("register spans");

        // Warm footers once via scan_size, then verify exact statistics directly.
        let _ = provider
            .scan_size(&ctx.state(), &[], &crate::scan_sizing::ScanScope::default())
            .await
            .expect("warm footers");

        let direct_scan = provider
            .scan(&ctx.state(), Some(&[1, 3]), &[], None)
            .await
            .expect("direct unfiltered scan");
        let stats = plan_stats(&direct_scan);
        assert_eq!(stats.num_rows, Precision::Exact(7));
        assert_eq!(stats.column_statistics[0].null_count, Precision::Exact(4));
        assert_eq!(
            stats.column_statistics[0].min_value,
            Precision::Exact(ScalarValue::Int64(Some(10)))
        );
        assert_eq!(
            stats.column_statistics[0].max_value,
            Precision::Exact(ScalarValue::Int64(Some(90)))
        );
        assert_eq!(stats.column_statistics[1].null_count, Precision::Exact(0));
        assert_eq!(
            stats.column_statistics[1].min_value,
            Precision::Exact(ScalarValue::TimestampMicrosecond(
                Some(1_700_000_000_000_000),
                Some("+00:00".into()),
            ))
        );
        assert_eq!(
            stats.column_statistics[1].max_value,
            Precision::Exact(ScalarValue::TimestampMicrosecond(
                Some(1_700_000_006_000_000),
                Some("+00:00".into()),
            ))
        );

        // Record store reads after footer warming; metadata-only aggregates must
        // issue ZERO store reads and optimize away DataSourceExec completely.
        let reads_before = log.ranges(u64::MAX).len();
        let df = ctx
            .sql(
                "SELECT count(*) AS c_all, count(duration_ms) AS c_dur, \
                 min(duration_ms) AS min_dur, max(duration_ms) AS max_dur, \
                 min(event_time) AS min_t, max(event_time) AS max_t \
                 FROM spans",
            )
            .await
            .expect("plan aggregates");
        let physical = df.create_physical_plan().await.expect("physical plan");
        let mut has_data_source = false;
        let _ = physical.apply(|node| {
            if node.downcast_ref::<DataSourceExec>().is_some() {
                has_data_source = true;
            }
            Ok(datafusion::common::tree_node::TreeNodeRecursion::Continue)
        });
        assert!(
            !has_data_source,
            "AggregateStatistics must eliminate DataSourceExec for exact cached Vortex footers; plan:\n{}",
            datafusion::physical_plan::displayable(physical.as_ref()).indent(true)
        );
        let batches = collect(physical, ctx.task_ctx())
            .await
            .expect("execute metadata-only aggregate");
        let reads_after = log.ranges(u64::MAX).len();
        assert_eq!(
            reads_after, reads_before,
            "metadata-only COUNT/MIN/MAX must perform zero object-store reads"
        );
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].num_rows(), 1);
        assert_eq!(
            batches[0]
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("c_all")
                .value(0),
            7
        );
        assert_eq!(
            batches[0]
                .column(1)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("c_dur")
                .value(0),
            3
        );
        assert_eq!(
            batches[0]
                .column(2)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("min_dur")
                .value(0),
            10
        );
        assert_eq!(
            batches[0]
                .column(3)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("max_dur")
                .value(0),
            90
        );
        assert_eq!(
            batches[0]
                .column(4)
                .as_any()
                .downcast_ref::<TimestampMicrosecondArray>()
                .expect("min_t")
                .value(0),
            1_700_000_000_000_000
        );
        assert_eq!(
            batches[0]
                .column(5)
                .as_any()
                .downcast_ref::<TimestampMicrosecondArray>()
                .expect("max_t")
                .value(0),
            1_700_000_006_000_000
        );
    }

    /// Strict safety invariant: any filter, live/memtable route, hot file,
    /// staged run, delete file, uncached/foreign-tenant footer, or missing/NaN
    /// column stat MUST keep statistics `Precision::Inexact` (or `Absent`),
    /// never exposing false exactness.
    ///
    /// # Panics
    ///
    /// Panics if any fallback condition exposes `Precision::Exact` or bypasses
    /// tenant seal validation.
    #[tokio::test]
    async fn exact_vortex_statistics_falls_back_to_inexact_on_every_unsafe_condition() {
        use datafusion::physical_plan::collect;

        let tenant = DataTenantId::new_v7();
        let foreign_tenant = DataTenantId::new_v7();
        let table = projection_fixture_table();
        let iceberg_provider = IcebergStaticTableProvider::try_new_from_table(table.clone())
            .await
            .expect("iceberg provider");
        let write_schema = iceberg_provider.schema();

        let batch = exact_stats_batch(
            &write_schema,
            &[Some(10), Some(20), Some(30)],
            &[
                1_700_000_000_000_000,
                1_700_000_001_000_000,
                1_700_000_002_000_000,
            ],
        );

        let (_dir, objects, _, snapshot) = exact_stats_fixture(true, &[(tenant, batch.clone())]);
        let ctx = datafusion::prelude::SessionContext::new_with_config(
            crate::resources::OracleSessionShape::for_test().session_config(),
        );

        // 1. Pushed filter present -> must stay Inexact and return filtered count.
        let filtered_provider = Arc::new(
            OracleTableProvider::try_new(OracleTableInputs {
                table: table.clone(),
                cached_snapshot: Some(Arc::clone(&snapshot)),
                objects: Arc::clone(&objects),
                hot_files: Vec::new(),
                context: exact_stats_context(tenant),
                table_name: "bifrost.traces.spans".to_owned(),
                live: None,
            })
            .await
            .expect("filtered provider"),
        );
        let filter_expr = col("duration_ms").gt(lit(15_i64));
        let filtered_scan = filtered_provider
            .scan(
                &ctx.state(),
                Some(&[1]),
                std::slice::from_ref(&filter_expr),
                None,
            )
            .await
            .expect("filtered scan");
        assert!(
            matches!(
                plan_stats(&filtered_scan).num_rows,
                Precision::Inexact(_) | Precision::Absent
            ),
            "filtered scan must never expose Precision::Exact"
        );
        ctx.register_table(
            "spans_filtered",
            filtered_provider as Arc<dyn TableProvider>,
        )
        .expect("register");
        let filtered_batches = ctx
            .sql("SELECT count(*) FROM spans_filtered WHERE duration_ms > 15")
            .await
            .expect("sql")
            .collect()
            .await
            .expect("collect");
        assert_eq!(
            filtered_batches[0]
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("count")
                .value(0),
            2
        );

        // 2. Live/memtable routes present -> must stay Inexact.
        let live_provider = OracleTableProvider::try_new(OracleTableInputs {
            table: table.clone(),
            cached_snapshot: Some(Arc::clone(&snapshot)),
            objects: Arc::clone(&objects),
            hot_files: Vec::new(),
            context: exact_stats_context(tenant),
            table_name: "bifrost.traces.spans".to_owned(),
            live: Some(one_live_route(tenant)),
        })
        .await
        .expect("live provider");
        let live_scan = live_provider
            .scan(&ctx.state(), Some(&[1]), &[], None)
            .await
            .expect("live scan");
        assert!(
            matches!(
                plan_stats(&live_scan).num_rows,
                Precision::Inexact(_) | Precision::Absent
            ),
            "live-route scan must never expose Precision::Exact"
        );

        // 3. Hot files present -> must stay Inexact.
        let hot_provider = OracleTableProvider::try_new(OracleTableInputs {
            table: table.clone(),
            cached_snapshot: Some(Arc::clone(&snapshot)),
            objects: Arc::clone(&objects),
            hot_files: vec![HotFileSource {
                location: snapshot.data_files[0].data_file_path.clone(),
                size_bytes: usize::try_from(snapshot.data_files[0].file_size_in_bytes)
                    .expect("size"),
                row_count: Some(3),
                event_time: unusable_event_time(),
            }],
            context: exact_stats_context(tenant),
            table_name: "bifrost.traces.spans".to_owned(),
            live: None,
        })
        .await
        .expect("hot provider");
        let hot_scan = hot_provider
            .scan(&ctx.state(), Some(&[1]), &[], None)
            .await
            .expect("hot scan");
        assert!(
            matches!(
                plan_stats(&hot_scan).num_rows,
                Precision::Inexact(_) | Precision::Absent
            ),
            "scan with hot_files must never expose Precision::Exact"
        );

        // 4. Staged run (HotObjects::Staged) -> hot_file_scan stays Inexact.
        let staged_objects = HotObjects::Staged {
            lease: None,
            decode_depot: None,
        };
        let staged_source =
            super::super::vortex_scan::vortex_source(&staged_objects, tenant, &write_schema);
        let staged_scan = hot_file_scan(
            staged_source,
            vec![HotFileSource {
                location: "/tmp/staged-run.vortex".to_owned(),
                size_bytes: 1024,
                row_count: Some(3),
                event_time: unusable_event_time(),
            }],
            &staged_objects,
            &write_schema,
            Some(FIXTURE_TIME_COLUMN),
            ctx.state().config().options(),
            None,
        )
        .expect("staged scan");
        assert!(
            matches!(
                plan_stats(&staged_scan).num_rows,
                Precision::Inexact(_) | Precision::Absent
            ),
            "staged scan must never expose Precision::Exact"
        );

        // 5. Delete files present -> refused (never exact).
        let mut delete_snapshot = crate::catalog::CachedPinnedSnapshot::empty_for_test();
        delete_snapshot.data_files = snapshot.data_files.clone();
        delete_snapshot.has_deletes = true;
        let delete_provider = OracleTableProvider::try_new(OracleTableInputs {
            table: table.clone(),
            cached_snapshot: Some(Arc::new(delete_snapshot)),
            objects: Arc::clone(&objects),
            hot_files: Vec::new(),
            context: exact_stats_context(tenant),
            table_name: "bifrost.traces.spans".to_owned(),
            live: None,
        })
        .await
        .expect("delete provider");
        assert!(
            delete_provider
                .scan(&ctx.state(), Some(&[1]), &[], None)
                .await
                .is_err(),
            "snapshot with delete files must be refused"
        );

        // 6. No metadata cache -> footers not cached/validated -> stays Inexact.
        let (_uncached_dir, uncached_objects, _, uncached_snapshot) =
            exact_stats_fixture(false, &[(tenant, batch.clone())]);
        let uncached_provider = OracleTableProvider::try_new(OracleTableInputs {
            table: table.clone(),
            cached_snapshot: Some(uncached_snapshot),
            objects: uncached_objects,
            hot_files: Vec::new(),
            context: exact_stats_context(tenant),
            table_name: "bifrost.traces.spans".to_owned(),
            live: None,
        })
        .await
        .expect("uncached provider");
        let uncached_scan = uncached_provider
            .scan(&ctx.state(), Some(&[1]), &[], None)
            .await
            .expect("uncached scan");
        assert!(
            matches!(
                plan_stats(&uncached_scan).num_rows,
                Precision::Inexact(_) | Precision::Absent
            ),
            "uncached-footer scan must never expose Precision::Exact"
        );

        // 7. Foreign-tenant sealed file -> seal check fails in cache_footers,
        // so stats stay Inexact AND executing COUNT(*) fails with
        // QueryTenantInvariant (zero tenant-isolation bypass).
        let (_foreign_dir, foreign_objects, _, foreign_snapshot) =
            exact_stats_fixture(true, &[(foreign_tenant, batch)]);
        let foreign_provider = Arc::new(
            OracleTableProvider::try_new(OracleTableInputs {
                table,
                cached_snapshot: Some(foreign_snapshot),
                objects: foreign_objects,
                hot_files: Vec::new(),
                context: exact_stats_context(tenant),
                table_name: "bifrost.traces.spans".to_owned(),
                live: None,
            })
            .await
            .expect("foreign provider"),
        );
        let foreign_scan = foreign_provider
            .scan(&ctx.state(), Some(&[1]), &[], None)
            .await
            .expect("foreign scan builds");
        assert!(
            matches!(
                plan_stats(&foreign_scan).num_rows,
                Precision::Inexact(_) | Precision::Absent
            ),
            "foreign-tenant file must never expose Precision::Exact"
        );
        ctx.register_table("spans_foreign", foreign_provider as Arc<dyn TableProvider>)
            .expect("register foreign");
        let foreign_plan = ctx
            .sql("SELECT count(*) FROM spans_foreign")
            .await
            .expect("plan foreign")
            .create_physical_plan()
            .await
            .expect("physical foreign");
        let err = collect(foreign_plan, ctx.task_ctx())
            .await
            .expect_err("foreign-tenant COUNT(*) must fail tenant proof");
        assert!(
            is_tenant_invariant_error(&err),
            "expected QueryTenantInvariant, got: {err}"
        );

        // 8. Missing/NaN column stats: num_rows stays Exact while the float
        // column with NaN or a missing column stays Absent for min/max.
        let float_schema = Arc::new(Schema::new(vec![
            Field::new("f", DataType::Float64, true),
            Field::new("only_in_query", DataType::Int64, true),
        ]));
        let float_storage_schema =
            Arc::new(Schema::new(vec![Field::new("f", DataType::Float64, true)]));
        let nan_batch = RecordBatch::try_new(
            Arc::clone(&float_storage_schema),
            vec![Arc::new(arrow::array::Float64Array::from(vec![
                Some(1.0),
                Some(f64::NAN),
                Some(5.0),
            ])) as ArrayRef],
        )
        .expect("nan batch");
        let nan_file =
            crate::vortex::tests::open(crate::vortex::tests::write_sealed(&nan_batch, &[], tenant));
        let nan_stats = crate::vortex::evidence::exact_vortex_statistics(
            &float_schema,
            &[(nan_file.footer(), float_storage_schema.as_ref())],
        )
        .expect("exact_vortex_statistics");
        assert_eq!(nan_stats.num_rows, Precision::Exact(3));
        assert_eq!(nan_stats.column_statistics[0].min_value, Precision::Absent);
        assert_eq!(nan_stats.column_statistics[0].max_value, Precision::Absent);
        assert_eq!(nan_stats.column_statistics[1].null_count, Precision::Absent);
        assert_eq!(nan_stats.column_statistics[1].min_value, Precision::Absent);
        assert_eq!(nan_stats.column_statistics[1].max_value, Precision::Absent);
    }

    /// Precomputed `VortexFileSizingSummary` matches footer-walk byte sizes
    /// identically, skips `LayoutReader` split pruning on single-zone
    /// non-Bloom columns while keeping it on Bloom columns, and
    /// `OracleTableProvider` retains multiple filter-set memos without
    /// thrashing on multi-scan queries.
    ///
    /// # Panics
    ///
    /// Panics if summary byte counts diverge from footer walks, pruning
    /// classification is wrong, or multi-scan memos overwrite each other.
    #[tokio::test]
    async fn vortex_sizing_summary_and_multi_scan_memo_preserve_exact_sizing() {
        let tenant = DataTenantId::new_v7();
        let table = projection_fixture_table();
        let iceberg_provider = IcebergStaticTableProvider::try_new_from_table(table.clone())
            .await
            .expect("iceberg provider");
        let write_schema = iceberg_provider.schema();
        let batch = exact_stats_batch(
            &write_schema,
            &[Some(10), Some(20), Some(30)],
            &[
                1_700_000_000_000_000,
                1_700_000_001_000_000,
                1_700_000_002_000_000,
            ],
        );
        let bytes_with_bloom = crate::vortex::tests::write_sealed(&batch, &["status_code"], tenant);
        let on_disk = u64::try_from(bytes_with_bloom.len()).expect("len");
        let file = crate::vortex::tests::open(bytes_with_bloom);
        let summary = crate::vortex::evidence::VortexFileSizingSummary::from_footer(file.footer());

        assert_eq!(
            summary.uncompressed_bytes(true, |_| true),
            crate::vortex::evidence::column_bytes(file.footer(), |_| true)
        );
        assert_eq!(
            summary.uncompressed_bytes(false, |c| c == "duration_ms" || c == FIXTURE_TIME_COLUMN),
            crate::vortex::evidence::column_bytes(file.footer(), |c| {
                c == "duration_ms" || c == FIXTURE_TIME_COLUMN
            })
        );
        assert_eq!(
            summary.compressed_bytes(false, on_disk, |c| c == "duration_ms"),
            crate::vortex::evidence::compressed_column_bytes(file.footer(), |c| {
                c == "duration_ms"
            })
        );
        assert!(
            !summary.needs_split_pruning(&["duration_ms".to_owned()]),
            "single-zone non-Bloom column must use synchronous file.can_prune"
        );
        assert!(
            summary.needs_split_pruning(&["status_code".to_owned()]),
            "Bloom column must still run split_pruning_evaluation"
        );

        // Multi-scan memo: two distinct filter sets stay memoized concurrently.
        let (_dir, objects, _, snapshot) = exact_stats_fixture(true, &[(tenant, batch)]);
        let provider = OracleTableProvider::try_new(OracleTableInputs {
            table,
            cached_snapshot: Some(snapshot),
            objects,
            hot_files: Vec::new(),
            context: exact_stats_context(tenant),
            table_name: "bifrost.traces.spans".to_owned(),
            live: None,
        })
        .await
        .expect("provider");
        let ctx = datafusion::prelude::SessionContext::new_with_config(
            crate::resources::OracleSessionShape::for_test().session_config(),
        );
        let filter_a = vec![col("duration_ms").eq(lit(10_i64))];
        let filter_b = vec![col("duration_ms").eq(lit(20_i64))];
        let scope_a = crate::scan_sizing::ScanScope {
            columns: vec!["duration_ms".to_owned()],
            filters: filter_a.clone(),
        };
        let scope_b = crate::scan_sizing::ScanScope {
            columns: vec!["duration_ms".to_owned()],
            filters: filter_b.clone(),
        };
        let _ = provider
            .scan_size(&ctx.state(), &filter_a, &scope_a)
            .await
            .expect("scan_size a");
        let _ = provider
            .scan_size(&ctx.state(), &filter_b, &scope_b)
            .await
            .expect("scan_size b");
        assert_eq!(
            provider.planned.lock().expect("planned").len(),
            2,
            "both filter sets must remain in planned memo"
        );
        assert_eq!(
            provider.pruned.lock().expect("pruned").len(),
            2,
            "both filter sets must remain in pruned memo"
        );
    }

    /// Two scans sharing one [`OracleTableProvider`] with identical `pushed`
    /// filters (`[]`) and different above-scan `scope.filters` must never
    /// pollute `self.pruned` or silently drop rows from either scan in either
    /// visitation order.
    ///
    /// # Panics
    ///
    /// Panics if sizing or physical execution fails, or if any row is lost in
    /// either visitation order.
    #[tokio::test]
    async fn pruned_memo_does_not_collide_on_above_scan_scope_filters() {
        use datafusion::physical_plan::collect;

        let tenant = DataTenantId::new_v7();
        let table = projection_fixture_table();
        let iceberg_provider = IcebergStaticTableProvider::try_new_from_table(table.clone())
            .await
            .expect("iceberg provider");
        let write_schema = iceberg_provider.schema();

        // Two files with disjoint duration_ms ranges: [10, 20] and [100, 200].
        let batch_low = exact_stats_batch(
            &write_schema,
            &[Some(10), Some(20)],
            &[1_700_000_000_000_000, 1_700_000_001_000_000],
        );
        let batch_high = exact_stats_batch(
            &write_schema,
            &[Some(100), Some(200)],
            &[1_700_000_002_000_000, 1_700_000_003_000_000],
        );
        let (_dir, objects, _, snapshot) =
            exact_stats_fixture(true, &[(tenant, batch_low), (tenant, batch_high)]);
        let ctx = datafusion::prelude::SessionContext::new_with_config(
            crate::resources::OracleSessionShape::for_test().session_config(),
        );

        let scope_low = crate::scan_sizing::ScanScope {
            columns: vec!["duration_ms".to_owned()],
            filters: vec![col("duration_ms").lt(lit(50_i64))],
        };
        let scope_high = crate::scan_sizing::ScanScope {
            columns: vec!["duration_ms".to_owned()],
            filters: vec![col("duration_ms").gt(lit(50_i64))],
        };
        let scope_all = crate::scan_sizing::ScanScope {
            columns: vec!["duration_ms".to_owned()],
            filters: Vec::new(),
        };

        let collect_durations = |batches: Vec<RecordBatch>| -> Vec<i64> {
            let mut vals: Vec<i64> = batches
                .iter()
                .flat_map(|b| {
                    let arr = b
                        .column(0)
                        .as_any()
                        .downcast_ref::<Int64Array>()
                        .expect("duration_ms");
                    (0..arr.len()).map(|i| arr.value(i)).collect::<Vec<_>>()
                })
                .collect();
            vals.sort_unstable();
            vals
        };

        for scopes in [
            [&scope_low, &scope_high],
            [&scope_high, &scope_low],
            [&scope_all, &scope_high],
            [&scope_high, &scope_all],
        ] {
            let provider = OracleTableProvider::try_new(OracleTableInputs {
                table: table.clone(),
                cached_snapshot: Some(Arc::clone(&snapshot)),
                objects: Arc::clone(&objects),
                hot_files: Vec::new(),
                context: exact_stats_context(tenant),
                table_name: "bifrost.traces.spans".to_owned(),
                live: None,
            })
            .await
            .expect("provider");

            for scope in scopes {
                let _ = provider
                    .scan_size(&ctx.state(), &[], scope)
                    .await
                    .expect("scan_size");
            }

            // Physical scan with `filters = []` must see all 4 rows from both
            // files, regardless of which above-scan scope filter ran last.
            let plan = provider
                .scan(&ctx.state(), Some(&[1]), &[], None)
                .await
                .expect("physical scan");
            let batches = collect(plan, ctx.task_ctx()).await.expect("collect");
            assert_eq!(
                collect_durations(batches),
                vec![10, 20, 100, 200],
                "above-scan scope predicates must never drop rows from another scan sharing pushed=[]"
            );
        }
    }

    /// Exceeding [`MAX_SCAN_MEMO_ENTRIES`] with distinct pushed filter sets
    /// keeps both `planned` and `pruned` memos bounded and recomputes evicted
    /// entries cleanly on a miss.
    ///
    /// # Panics
    ///
    /// Panics if either memo exceeds [`MAX_SCAN_MEMO_ENTRIES`] or if scanning
    /// an evicted or retained filter returns wrong results.
    #[tokio::test]
    async fn scan_memos_stay_bounded_and_recompute_cleanly_on_eviction() {
        use datafusion::physical_plan::collect;

        let tenant = DataTenantId::new_v7();
        let table = projection_fixture_table();
        let iceberg_provider = IcebergStaticTableProvider::try_new_from_table(table.clone())
            .await
            .expect("iceberg provider");
        let write_schema = iceberg_provider.schema();

        let durations: Vec<Option<i64>> = (0..16).map(Some).collect();
        let times: Vec<i64> = (0..16).map(|i| 1_700_000_000_000_000 + i).collect();
        let batch = exact_stats_batch(&write_schema, &durations, &times);
        let (_dir, objects, _, snapshot) = exact_stats_fixture(true, &[(tenant, batch)]);

        let provider = OracleTableProvider::try_new(OracleTableInputs {
            table,
            cached_snapshot: Some(snapshot),
            objects,
            hot_files: Vec::new(),
            context: exact_stats_context(tenant),
            table_name: "bifrost.traces.spans".to_owned(),
            live: None,
        })
        .await
        .expect("provider");
        let ctx = datafusion::prelude::SessionContext::new_with_config(
            crate::resources::OracleSessionShape::for_test().session_config(),
        );

        let total_filters = MAX_SCAN_MEMO_ENTRIES + 4;
        for idx in 0..total_filters {
            let filter = vec![col("duration_ms").eq(lit(i64::try_from(idx).expect("idx")))];
            let scope = crate::scan_sizing::ScanScope {
                columns: vec!["duration_ms".to_owned()],
                filters: filter.clone(),
            };
            let _ = provider
                .scan_size(&ctx.state(), &filter, &scope)
                .await
                .expect("scan_size");
            assert!(
                provider.planned.lock().expect("planned").len() <= MAX_SCAN_MEMO_ENTRIES,
                "planned memo must never exceed MAX_SCAN_MEMO_ENTRIES"
            );
            assert!(
                provider.pruned.lock().expect("pruned").len() <= MAX_SCAN_MEMO_ENTRIES,
                "pruned memo must never exceed MAX_SCAN_MEMO_ENTRIES"
            );
        }
        assert_eq!(
            provider.planned.lock().expect("planned").len(),
            MAX_SCAN_MEMO_ENTRIES
        );
        assert_eq!(
            provider.pruned.lock().expect("pruned").len(),
            MAX_SCAN_MEMO_ENTRIES
        );

        // First filter was evicted; scanning it must recompute cleanly and
        // still keep the memo bounded.
        let evicted_filter = vec![col("duration_ms").eq(lit(0_i64))];
        let evicted_plan = provider
            .scan(&ctx.state(), Some(&[1]), &evicted_filter, None)
            .await
            .expect("evicted scan");
        let evicted_rows: usize = collect(evicted_plan, ctx.task_ctx())
            .await
            .expect("collect evicted")
            .iter()
            .map(RecordBatch::num_rows)
            .sum();
        assert!(
            evicted_rows >= 1,
            "evicted scan must recompute and read file"
        );
        assert!(
            provider.planned.lock().expect("planned").len() <= MAX_SCAN_MEMO_ENTRIES,
            "recomputation after eviction must remain bounded"
        );

        // Most recent filter was retained; scanning it must also succeed.
        let retained_filter =
            vec![col("duration_ms").eq(lit(i64::try_from(total_filters - 1).expect("last idx")))];
        let retained_plan = provider
            .scan(&ctx.state(), Some(&[1]), &retained_filter, None)
            .await
            .expect("retained scan");
        let retained_rows: usize = collect(retained_plan, ctx.task_ctx())
            .await
            .expect("collect retained")
            .iter()
            .map(RecordBatch::num_rows)
            .sum();
        assert!(retained_rows >= 1, "retained scan must read file");
    }

    /// `RangeCache` write admission uses each scan's own memoized
    /// `compressed_bytes` regardless of sizing/planning order, and falls back
    /// conservatively to total on-disk `size_bytes` on a memo miss.
    ///
    /// # Panics
    ///
    /// Panics if fixture construction fails or if either scan's cache-write
    /// admission decision depends on the other scan's order.
    #[tokio::test]
    async fn range_cache_admission_uses_per_scan_compressed_bytes_regardless_of_order() {
        let tenant = DataTenantId::new_v7();
        let table = projection_fixture_table();
        let iceberg_provider = IcebergStaticTableProvider::try_new_from_table(table.clone())
            .await
            .expect("iceberg provider");
        let write_schema = iceberg_provider.schema();

        // Small file: 2 rows with tiny constant payload, duration_ms = 10.
        let small_batch = exact_stats_batch(
            &write_schema,
            &[Some(10), Some(10)],
            &[1_700_000_000_000_000, 1_700_000_001_000_000],
        );

        // Large file: 512 rows with high-entropy 256-byte payloads, duration_ms = 200.
        let mut state: u64 = 0x517c_c1b7_2722_0a95;
        let mut next_ascii = || -> char {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let idx = u8::try_from((state >> 56) % 26).expect("mod 26");
            (b'a' + idx) as char
        };
        let n = 512_usize;
        let large_payloads: Vec<String> = (0..n)
            .map(|_| (0..256).map(|_| next_ascii()).collect())
            .collect();
        let large_statuses: Vec<&str> = (0..n).map(|_| "STATUS_CODE_OK").collect();
        let large_durations: Vec<Option<i64>> = (0..n).map(|_| Some(200)).collect();
        let large_times: Vec<i64> = (0..n)
            .map(|i| 1_700_000_010_000_000 + i64::try_from(i).expect("i"))
            .collect();
        let large_batch = RecordBatch::try_new(
            Arc::clone(&write_schema),
            vec![
                Arc::new(StringArray::from(large_payloads)) as ArrayRef,
                Arc::new(Int64Array::from(large_durations)) as ArrayRef,
                Arc::new(StringArray::from(large_statuses)) as ArrayRef,
                Arc::new(TimestampMicrosecondArray::from(large_times).with_timezone("+00:00"))
                    as ArrayRef,
            ],
        )
        .expect("large batch");

        let (_dir, objects, _, snapshot) =
            exact_stats_fixture(true, &[(tenant, small_batch), (tenant, large_batch)]);
        let ctx = datafusion::prelude::SessionContext::new_with_config(
            crate::resources::OracleSessionShape::for_test().session_config(),
        );

        let small_filter = vec![col("duration_ms").eq(lit(10_i64))];
        let large_filter = vec![col("duration_ms").eq(lit(200_i64))];
        let small_scope = crate::scan_sizing::ScanScope {
            columns: vec!["unused_payload".to_owned(), "duration_ms".to_owned()],
            filters: small_filter.clone(),
        };
        let large_scope = crate::scan_sizing::ScanScope {
            columns: vec!["unused_payload".to_owned(), "duration_ms".to_owned()],
            filters: large_filter.clone(),
        };

        for order in [
            [(&large_filter, &large_scope), (&small_filter, &small_scope)],
            [(&small_filter, &small_scope), (&large_filter, &large_scope)],
        ] {
            let provider = OracleTableProvider::try_new(OracleTableInputs {
                table: table.clone(),
                cached_snapshot: Some(Arc::clone(&snapshot)),
                objects: Arc::clone(&objects),
                hot_files: Vec::new(),
                context: exact_stats_context(tenant),
                table_name: "bifrost.traces.spans".to_owned(),
                live: None,
            })
            .await
            .expect("provider");

            for (filter, scope) in order {
                let _ = provider
                    .scan_size(&ctx.state(), filter, scope)
                    .await
                    .expect("scan_size");
            }

            let small_key = normalize_filter_key(&small_filter);
            let large_key = normalize_filter_key(&large_filter);
            let (small_plan, large_plan) = {
                let guard = provider.pruned.lock().expect("pruned");
                let s = guard
                    .iter()
                    .find(|(k, _)| *k == small_key)
                    .expect("small plan")
                    .1
                    .clone();
                let l = guard
                    .iter()
                    .find(|(k, _)| *k == large_key)
                    .expect("large plan")
                    .1
                    .clone();
                (s, l)
            };

            assert!(
                small_plan.compressed_bytes < large_plan.compressed_bytes,
                "small scan ({}) must have fewer compressed bytes than large scan ({})",
                small_plan.compressed_bytes,
                large_plan.compressed_bytes
            );
            let ceiling = u64::midpoint(small_plan.compressed_bytes, large_plan.compressed_bytes);
            assert!(
                should_admit_cache_writes_for_scan(
                    &small_plan.surviving_files,
                    Some(small_plan.compressed_bytes),
                    None,
                    ceiling,
                ),
                "small scan below ceiling must admit cache writes regardless of sizing order"
            );
            assert!(
                !should_admit_cache_writes_for_scan(
                    &large_plan.surviving_files,
                    Some(large_plan.compressed_bytes),
                    None,
                    ceiling,
                ),
                "large scan above ceiling must reject cache writes regardless of sizing order"
            );
            // Conservative memo-miss policy: sums full on-disk size_bytes.
            assert!(
                !should_admit_cache_writes_for_scan(
                    &large_plan.surviving_files,
                    None,
                    None,
                    ceiling
                ),
                "memo miss on large files must conservatively reject cache writes"
            );
        }
    }

    /// On a `PrePrunedPlan` memo miss (for example when an above-scan filter
    /// prevents memoizing `PrePrunedPlan`), `projected_compressed_bytes` uses
    /// each file's cached `VortexFileSizingSummary` for projected columns and
    /// falls back to full on-disk `size_bytes` only for files whose footer
    /// summary is unavailable:
    /// 1. Projected columns fit under `cache_limit_bytes` even when total
    ///    `file.size_bytes` exceeds it -> admits cache writes (`true`).
    /// 2. Projected columns exceed `cache_limit_bytes` -> rejects (`false`).
    /// 3. Missing footer summary -> falls back to `file.size_bytes` for that
    ///    file while keeping cached summaries for other files.
    ///
    /// # Panics
    ///
    /// Panics if fixture construction or any admission assertion fails.
    #[tokio::test]
    async fn range_cache_admission_on_memo_miss_uses_projected_footer_summary() {
        let tenant = DataTenantId::new_v7();
        let table = projection_fixture_table();
        let iceberg_provider = IcebergStaticTableProvider::try_new_from_table(table.clone())
            .await
            .expect("iceberg provider");
        let write_schema = iceberg_provider.schema();

        let make_large_batch = |seed: u64, duration: i64| -> RecordBatch {
            let mut state: u64 = seed;
            let mut next_ascii = || -> char {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                let idx = u8::try_from((state >> 56) % 26).expect("mod 26");
                (b'a' + idx) as char
            };
            let n = 512_usize;
            let payloads: Vec<String> = (0..n)
                .map(|_| (0..256).map(|_| next_ascii()).collect())
                .collect();
            let statuses: Vec<&str> = (0..n).map(|_| "STATUS_CODE_OK").collect();
            let durations: Vec<Option<i64>> = (0..n).map(|_| Some(duration)).collect();
            let times: Vec<i64> = (0..n)
                .map(|i| 1_700_000_010_000_000 + i64::try_from(i).expect("i"))
                .collect();
            RecordBatch::try_new(
                Arc::clone(&write_schema),
                vec![
                    Arc::new(StringArray::from(payloads)) as ArrayRef,
                    Arc::new(Int64Array::from(durations)) as ArrayRef,
                    Arc::new(StringArray::from(statuses)) as ArrayRef,
                    Arc::new(TimestampMicrosecondArray::from(times).with_timezone("+00:00"))
                        as ArrayRef,
                ],
            )
            .expect("large batch")
        };

        let batch_a = make_large_batch(0x517c_c1b7_2722_0a95, 100);
        let batch_b = make_large_batch(0x9e37_79b9_7f4a_7c15, 200);
        let (_dir, objects, _, snapshot) =
            exact_stats_fixture(true, &[(tenant, batch_a), (tenant, batch_b)]);
        let ctx = datafusion::prelude::SessionContext::new_with_config(
            crate::resources::OracleSessionShape::for_test().session_config(),
        );

        let provider = OracleTableProvider::try_new(OracleTableInputs {
            table: table.clone(),
            cached_snapshot: Some(Arc::clone(&snapshot)),
            objects: Arc::clone(&objects),
            hot_files: Vec::new(),
            context: exact_stats_context(tenant),
            table_name: "bifrost.traces.spans".to_owned(),
            live: None,
        })
        .await
        .expect("provider");

        // Simulate an above-scan filter (pushed is empty, scope has a filter),
        // which intentionally skips storing `PrePrunedPlan` in `self.pruned`.
        let above_scan_scope = crate::scan_sizing::ScanScope {
            columns: vec!["duration_ms".to_owned()],
            filters: vec![col("duration_ms").gt(lit(50_i64))],
        };
        let _ = provider
            .scan_size(&ctx.state(), &[], &above_scan_scope)
            .await
            .expect("scan_size");
        assert!(
            provider.pruned.lock().expect("pruned").is_empty(),
            "above-scan filter must leave pruned memo empty (memo miss)"
        );

        let planned = provider
            .planned_files(&ctx.state(), &[])
            .await
            .expect("planned_files");
        assert_eq!(planned.kept.len(), 2);
        assert!(
            planned.footers.iter().all(Option::is_some),
            "both files must have cached footer summaries"
        );

        let total_on_disk: u64 = planned
            .kept
            .iter()
            .map(|f| u64::try_from(f.size_bytes).expect("size"))
            .sum();
        let narrow_schema = Schema::new(vec![
            write_schema
                .field_with_name("duration_ms")
                .expect("field")
                .clone(),
        ]);
        let wide_schema = Schema::new(vec![
            write_schema
                .field_with_name("unused_payload")
                .expect("field")
                .clone(),
        ]);

        let narrow_compressed =
            projected_compressed_bytes(&planned.kept, &planned.footers, &narrow_schema);
        let wide_compressed =
            projected_compressed_bytes(&planned.kept, &planned.footers, &wide_schema);

        assert!(
            narrow_compressed < wide_compressed && wide_compressed <= total_on_disk,
            "narrow ({narrow_compressed}) must be strictly smaller than wide ({wide_compressed}) <= on-disk ({total_on_disk})"
        );

        // Ceiling sits strictly between narrow projected bytes and wide/on-disk bytes.
        let ceiling = u64::midpoint(narrow_compressed, wide_compressed);
        assert!(
            total_on_disk > ceiling,
            "total on-disk bytes ({total_on_disk}) must exceed ceiling ({ceiling})"
        );

        // Case 1: Memo miss with cached footer summaries where projected columns
        // fit under `ceiling` -> admits cache writes even though total
        // `file.size_bytes` exceeds `ceiling`.
        assert!(
            should_admit_cache_writes_for_scan(
                &planned.kept,
                Some(narrow_compressed),
                None,
                ceiling,
            ),
            "narrow projection on memo miss must admit cache writes"
        );

        // Case 2: Memo miss where projected columns exceed `ceiling` -> rejects.
        assert!(
            !should_admit_cache_writes_for_scan(
                &planned.kept,
                Some(wide_compressed),
                None,
                ceiling,
            ),
            "wide projection exceeding ceiling on memo miss must reject cache writes"
        );

        // Case 2b: Wide projection exceeding `ceiling` WITH a pushed filter on
        // the narrow column -> filter column bytes fit within `ceiling`, so
        // RangeCache writes are admitted.
        let filter_bytes = filter_column_compressed_bytes(
            &planned.kept,
            &planned.kept,
            &planned.footers,
            &[col("duration_ms").eq(lit(100_i64))],
            &wide_schema,
            &write_schema,
        );
        assert_eq!(filter_bytes, Some(narrow_compressed));
        assert!(
            should_admit_cache_writes_for_scan(
                &planned.kept,
                Some(wide_compressed),
                filter_bytes,
                ceiling,
            ),
            "wide projection with selective filter whose filter column fits must admit cache writes"
        );

        // Case 3: Missing footer summary for one file -> falls back to full
        // on-disk `size_bytes` for that file while using cached summary for the
        // other file.
        let partial_footers = vec![planned.footers[0].clone(), None];
        let partial_compressed =
            projected_compressed_bytes(&planned.kept, &partial_footers, &narrow_schema);
        let file0_narrow =
            projected_compressed_bytes(&planned.kept[..1], &planned.footers[..1], &narrow_schema);
        let file1_on_disk = u64::try_from(planned.kept[1].size_bytes).expect("file1 size");
        assert_eq!(
            partial_compressed,
            file0_narrow.saturating_add(file1_on_disk),
            "missing footer must fall back to on-disk size_bytes for that file only"
        );
        assert!(
            !should_admit_cache_writes_for_scan(
                &planned.kept,
                Some(partial_compressed),
                None,
                file1_on_disk.saturating_sub(1),
            ),
            "fallback to on-disk size_bytes must reject when exceeding ceiling"
        );
    }

    /// On a `PrePrunedPlan` memo miss reading a **renamed** column (same
    /// Iceberg `PARQUET:field_id`, different Arrow field name),
    /// `projected_compressed_bytes` resolves the field ID against each cached
    /// file's sealed `storage_schema` to account for the original summary
    /// column's compressed bytes:
    /// 1. Renamed wide column exceeding `cache_limit_bytes` rejects
    ///    `RangeCache` writes (`false`) instead of contributing 0 bytes.
    /// 2. Renamed wide column fitting under `cache_limit_bytes` admits
    ///    `RangeCache` writes (`true`).
    /// 3. Partial `PARQUET:field_id` metadata conservatively falls back to
    ///    full on-disk `size_bytes`.
    ///
    /// # Panics
    ///
    /// Panics if fixture construction or any admission assertion fails.
    #[tokio::test]
    async fn range_cache_admission_on_memo_miss_resolves_renamed_column_by_field_id() {
        let tenant = DataTenantId::new_v7();
        let table = projection_fixture_table();
        let iceberg_provider = IcebergStaticTableProvider::try_new_from_table(table.clone())
            .await
            .expect("iceberg provider");
        let write_schema = iceberg_provider.schema();

        let mut state: u64 = 0x517c_c1b7_2722_0a95;
        let mut next_ascii = || -> char {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let idx = u8::try_from((state >> 56) % 26).expect("mod 26");
            (b'a' + idx) as char
        };
        let n = 512_usize;
        let payloads: Vec<String> = (0..n)
            .map(|_| (0..256).map(|_| next_ascii()).collect())
            .collect();
        let statuses: Vec<&str> = (0..n).map(|_| "STATUS_CODE_OK").collect();
        let durations: Vec<Option<i64>> = (0..n).map(|_| Some(100)).collect();
        let times: Vec<i64> = (0..n)
            .map(|i| 1_700_000_010_000_000 + i64::try_from(i).expect("i"))
            .collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&write_schema),
            vec![
                Arc::new(StringArray::from(payloads)) as ArrayRef,
                Arc::new(Int64Array::from(durations)) as ArrayRef,
                Arc::new(StringArray::from(statuses)) as ArrayRef,
                Arc::new(TimestampMicrosecondArray::from(times).with_timezone("+00:00"))
                    as ArrayRef,
            ],
        )
        .expect("large batch");

        let (_dir, objects, _, snapshot) = exact_stats_fixture(true, &[(tenant, batch)]);
        let ctx = datafusion::prelude::SessionContext::new_with_config(
            crate::resources::OracleSessionShape::for_test().session_config(),
        );
        let provider = OracleTableProvider::try_new(OracleTableInputs {
            table: table.clone(),
            cached_snapshot: Some(Arc::clone(&snapshot)),
            objects: Arc::clone(&objects),
            hot_files: Vec::new(),
            context: exact_stats_context(tenant),
            table_name: "bifrost.traces.spans".to_owned(),
            live: None,
        })
        .await
        .expect("provider");

        let planned = provider
            .planned_files(&ctx.state(), &[])
            .await
            .expect("planned_files");
        assert_eq!(planned.kept.len(), 1);
        assert!(planned.footers[0].is_some());

        let original_payload = write_schema
            .field_with_name("unused_payload")
            .expect("unused_payload field");
        assert!(
            original_payload
                .metadata()
                .contains_key(crate::tables::fields::PARQUET_FIELD_ID),
            "fixture field must carry PARQUET:field_id"
        );
        let original_schema = Schema::new(vec![original_payload.clone()]);
        let renamed_payload = original_payload.clone().with_name("renamed_payload");
        let renamed_schema = Schema::new(vec![renamed_payload]);

        let original_compressed =
            projected_compressed_bytes(&planned.kept, &planned.footers, &original_schema);
        let renamed_compressed =
            projected_compressed_bytes(&planned.kept, &planned.footers, &renamed_schema);
        assert!(
            original_compressed > 0,
            "original payload column must report positive compressed bytes"
        );
        assert_eq!(
            renamed_compressed, original_compressed,
            "renamed column with matching PARQUET:field_id must resolve to original summary column bytes"
        );

        // Exceeding cache ceiling -> rejects RangeCache writes.
        assert!(
            !should_admit_cache_writes_for_scan(
                &planned.kept,
                Some(renamed_compressed),
                None,
                renamed_compressed.saturating_sub(1),
            ),
            "renamed column exceeding cache ceiling must reject RangeCache writes"
        );
        // Fitting within cache ceiling -> admits RangeCache writes.
        assert!(
            should_admit_cache_writes_for_scan(
                &planned.kept,
                Some(renamed_compressed),
                None,
                renamed_compressed,
            ),
            "renamed column fitting under cache ceiling must admit RangeCache writes"
        );

        // Partial PARQUET:field_id metadata -> conservative fallback to on-disk size_bytes.
        let duration_no_id = write_schema
            .field_with_name("duration_ms")
            .expect("duration_ms")
            .clone()
            .with_metadata(std::collections::HashMap::new());
        let partial_id_schema = Schema::new(vec![
            original_payload.clone().with_name("renamed_payload"),
            duration_no_id,
        ]);
        let on_disk = u64::try_from(planned.kept[0].size_bytes).expect("size");
        assert_eq!(
            projected_compressed_bytes(&planned.kept, &planned.footers, &partial_id_schema),
            on_disk,
            "partial PARQUET:field_id metadata must conservatively fall back to file.size_bytes"
        );
    }

    /// Extracts the single [`crate::oracle::fused::top_k_scan::PartSortEvidence`]
    /// attached to the first `PartitionedFile` inside a `DataSourceExec`.
    ///
    /// # Panics
    ///
    /// Panics if `plan` is not a `DataSourceExec` backed by a `FileScanConfig`
    /// carrying a `PartitionedFile` with `PartSortEvidence`.
    fn extract_single_sort_evidence(
        plan: &Arc<dyn ExecutionPlan>,
    ) -> crate::oracle::fused::top_k_scan::PartSortEvidence {
        let exec = (plan.as_ref() as &dyn std::any::Any)
            .downcast_ref::<DataSourceExec>()
            .expect("plan must be DataSourceExec");
        let cfg = (exec.data_source().as_ref() as &dyn std::any::Any)
            .downcast_ref::<FileScanConfig>()
            .expect("data source must be FileScanConfig");
        let file = cfg
            .file_groups
            .iter()
            .flat_map(FileGroup::iter)
            .next()
            .expect("plan must contain one PartitionedFile");
        file.extensions
            .get::<crate::oracle::fused::top_k_scan::PartSortEvidence>()
            .expect("PartitionedFile must carry PartSortEvidence")
            .clone()
    }

    /// Repeated scan plan construction across BOTH `metadata_cache` and
    /// `immutable_file_cache` lookup branches shares the exact pool-charged
    /// [`crate::storage::file_cache::PreparedFileIndex`] backing with zero
    /// granule-vector copies, preserves its `OracleMetadataResources` charge
    /// across cache eviction until the final scan borrower drops, and isolates
    /// prepared indexes strictly by tenant.
    ///
    /// # Panics
    ///
    /// Panics if fixture setup fails or any pointer-identity, allocation,
    /// memory-charge, or tenant-isolation invariant is violated.
    #[tokio::test]
    async fn prepared_index_shared_owner_budget() {
        const NUM_COLUMNS: u32 = 64;
        const GRANULES_PER_COL: usize = 256;
        const REPEATED_SCANS: usize = 8;

        let tenant_a = DataTenantId::new_v7();
        let tenant_b = DataTenantId::new_v7();
        let table = projection_fixture_table();
        let iceberg_provider = IcebergStaticTableProvider::try_new_from_table(table.clone())
            .await
            .expect("iceberg provider");
        let schema = iceberg_provider.schema();

        let batch = exact_stats_batch(&schema, &[Some(10), Some(20)], &[1_000, 2_000]);
        let (_dir, objects, _, base_snapshot) = exact_stats_fixture(true, &[(tenant_a, batch)]);
        let storage = objects.storage();
        let metadata_cache = storage
            .metadata_cache()
            .expect("test storage must enable metadata_cache");
        let file_cache = storage
            .immutable_file_cache()
            .expect("test storage must enable immutable_file_cache");
        let metadata_resources = storage
            .metadata_resources()
            .expect("test storage must enable metadata_resources");

        let data_file = &base_snapshot.data_files[0];
        let location = data_file.data_file_path.clone();
        let size_bytes = usize::try_from(data_file.file_size_in_bytes).expect("size fits usize");
        let record_count = data_file.record_count;
        let rel_path = objects.relativize(&location).expect("relativize location");

        let build_wide_index = || {
            let wide_columns: Vec<PreparedColumnStats> = (1..=NUM_COLUMNS)
                .map(|col_id| {
                    let granules: Vec<GranuleStats> = (0..GRANULES_PER_COL)
                        .map(|g| {
                            let start = u64::try_from(g * 8_192).expect("start fits u64");
                            let end = start + 8_192;
                            let lo = i64::try_from(g * 100).expect("lo fits i64");
                            let hi = lo + 99;
                            GranuleStats {
                                row_range: (start, end),
                                min: Some(StatScalar::I64(lo)),
                                max: Some(StatScalar::I64(hi)),
                                non_null: Some(8_192),
                                null_count: Some(0),
                                nan_count: None,
                                sum_i128: Some(i128::from(lo) * 8_192),
                                sum_overflow: false,
                                dict_code_range: None,
                                exact: true,
                            }
                        })
                        .collect();
                    PreparedColumnStats {
                        col_id,
                        file_stats: GranuleStats {
                            row_range: (0, u64::try_from(GRANULES_PER_COL * 8_192).expect("rows")),
                            min: Some(StatScalar::I64(0)),
                            max: Some(StatScalar::I64(
                                i64::try_from(GRANULES_PER_COL * 100).expect("hi"),
                            )),
                            non_null: Some(u32::try_from(GRANULES_PER_COL * 8_192).expect("nn")),
                            null_count: Some(0),
                            nan_count: None,
                            sum_i128: None,
                            sum_overflow: false,
                            dict_code_range: None,
                            exact: true,
                        },
                        granules,
                    }
                })
                .collect();
            PreparedFileIndex {
                row_count: u64::try_from(GRANULES_PER_COL * 8_192).expect("row_count"),
                granule_rows: 8_192,
                columns: wide_columns,
            }
        };

        let wide_index = build_wide_index();
        let index_retained_bytes = wide_index.retained_bytes();
        assert!(
            index_retained_bytes > 1024 * 1024,
            "fixture PreparedFileIndex must be realistic multi-granule scale (>1 MiB), got {index_retained_bytes}"
        );

        let key_a = PreparedIndexKey {
            tenant_id: tenant_a,
            object: ObjectIdentity::from_path(&rel_path, None),
        };
        let outcome = file_cache
            .get_or_insert_prepared_index::<std::convert::Infallible>(
                key_a,
                index_retained_bytes,
                || Ok(wide_index),
            )
            .expect("admit wide PreparedFileIndex");
        let charged_entry = match outcome {
            crate::storage::file_cache::CacheOutcome::Cached(entry) => entry,
            crate::storage::file_cache::CacheOutcome::Uncached(_) => {
                panic!("wide PreparedFileIndex must be admitted into ImmutableFileCache");
            }
        };
        let expected_index_charge =
            u64::try_from(charged_entry.retained_bytes()).expect("charge fits u64");
        assert!(
            charged_entry.is_reserved(),
            "admitted PreparedFileIndex must hold an active OracleMetadataResources reservation"
        );
        assert_eq!(
            metadata_resources.process_memory_used_bytes(),
            expected_index_charge,
            "OracleMetadataResources must reflect the admitted PreparedFileIndex charge"
        );

        // Build a CachedPinnedSnapshot with a non-empty Iceberg SortOrder for this file.
        let sort_order = iceberg::spec::SortOrder::builder()
            .with_order_id(1)
            .with_sort_field(
                iceberg::spec::SortField::builder()
                    .source_id(1)
                    .transform(iceberg::spec::Transform::Identity)
                    .direction(iceberg::spec::SortDirection::Ascending)
                    .null_order(iceberg::spec::NullOrder::Last)
                    .build(),
            )
            .build_unbound()
            .expect("valid sort order");
        let mut snapshot = Arc::into_inner(base_snapshot).expect("unique test snapshot");
        snapshot.sort_orders.insert(1, sort_order);
        snapshot.file_sort_order_ids.insert(location.clone(), 1);
        let snapshot = Arc::new(snapshot);

        let hot_file = HotFileSource {
            location: location.clone(),
            size_bytes,
            row_count: Some(record_count),
            event_time: unusable_event_time(),
        };
        let hot_objects = HotObjects::Warehouse(Arc::clone(&objects));
        let options = Arc::new(ConfigOptions::default());
        let build_scan = |tenant: DataTenantId| {
            let source: Arc<dyn FileSource> = Arc::new(ParquetSource::new(Arc::clone(&schema)));
            hot_file_scan_with_statistics(
                source,
                vec![hot_file.clone()],
                &hot_objects,
                &schema,
                None,
                &options,
                (Some(1), None, Some(snapshot.as_ref()), Some(tenant)),
            )
            .expect("hot_file_scan_with_statistics")
        };

        // Branch 2 (`immutable_file_cache` fallback): `metadata_cache` has never
        // opened this file, so lookup must resolve through `immutable_file_cache`
        // with pointer-identical sharing and zero granule-vector copies.
        assert!(
            super::super::vortex_scan::try_get_cached_vortex_file(
                metadata_cache,
                &rel_path,
                tenant_a,
                u64::try_from(size_bytes).expect("size u64"),
            )
            .is_none(),
            "metadata_cache must be empty before testing immutable_file_cache branch"
        );
        let (mut branch2_plans, branch2_allocs) =
            super::super::fused::test_support::count_thread_allocation_stats(|| {
                (0..REPEATED_SCANS)
                    .map(|_| build_scan(tenant_a))
                    .collect::<Vec<_>>()
            });
        for plan in &branch2_plans {
            let evidence = extract_single_sort_evidence(plan);
            let idx = evidence
                .prepared_index
                .as_ref()
                .expect("immutable_file_cache branch must attach PreparedFileIndex");
            assert!(
                std::ptr::eq(idx.as_index(), charged_entry.value()),
                "immutable_file_cache branch must share pointer-identical PreparedFileIndex"
            );
            assert!(
                std::ptr::eq(idx.columns.as_ptr(), charged_entry.value().columns.as_ptr()),
                "immutable_file_cache branch must not copy PreparedColumnStats vec"
            );
            assert!(
                std::ptr::eq(
                    idx.columns[0].granules.as_ptr(),
                    charged_entry.value().columns[0].granules.as_ptr(),
                ),
                "immutable_file_cache branch must not copy GranuleStats vec"
            );
        }
        assert!(
            branch2_allocs.allocated_bytes < index_retained_bytes / 4,
            "immutable_file_cache branch must perform 0 PreparedFileIndex deep copies across {REPEATED_SCANS} scans: allocated={} vs single_index={index_retained_bytes}",
            branch2_allocs.allocated_bytes
        );

        // Tenant separation on Branch 2: tenant_b must NOT resolve tenant_a's
        // prepared index from `immutable_file_cache`.
        let tenant_b_branch2_plan = build_scan(tenant_b);
        let tenant_b_branch2_ev = extract_single_sort_evidence(&tenant_b_branch2_plan);
        assert!(
            tenant_b_branch2_ev.prepared_index.is_none(),
            "tenant_b must not resolve tenant_a's PreparedFileIndex via immutable_file_cache"
        );
        drop(tenant_b_branch2_plan);

        // Retain one surviving scan plan borrower, drop all other plans and our
        // direct charged_entry handle, then evict/clear `immutable_file_cache`.
        let final_borrower_plan = branch2_plans.pop().expect("at least one plan");
        drop(branch2_plans);
        drop(charged_entry);
        file_cache.clear();

        assert!(
            file_cache.get_prepared_index(&key_a).is_none(),
            "PreparedFileIndex must be evicted from ImmutableFileCache"
        );
        assert_eq!(
            metadata_resources.process_memory_used_bytes(),
            expected_index_charge,
            "OracleMetadataResources charge must survive cache eviction while a scan plan retains PartSortEvidence"
        );

        // Dropping the final scan borrower must release the pool charge back to 0.
        drop(final_borrower_plan);
        assert_eq!(
            metadata_resources.process_memory_used_bytes(),
            0,
            "OracleMetadataResources charge must return to 0 once the final scan borrower drops"
        );

        // Re-admit a wide PreparedFileIndex, warm `metadata_cache` via the real
        // `OracleTableProvider::planned_files` path, attach the charged entry,
        // and then clear `immutable_file_cache` so Branch 1 (`metadata_cache`
        // hit) is tested in complete isolation.
        let outcome_b1 = file_cache
            .get_or_insert_prepared_index::<std::convert::Infallible>(
                key_a,
                index_retained_bytes,
                || Ok(build_wide_index()),
            )
            .expect("re-admit wide PreparedFileIndex");
        let charged_entry_b1 = match outcome_b1 {
            crate::storage::file_cache::CacheOutcome::Cached(entry) => entry,
            crate::storage::file_cache::CacheOutcome::Uncached(_) => {
                panic!("wide PreparedFileIndex must be re-admitted into ImmutableFileCache");
            }
        };
        let ctx = datafusion::prelude::SessionContext::new_with_config(
            crate::resources::OracleSessionShape::for_test().session_config(),
        );
        let provider = OracleTableProvider::try_new(OracleTableInputs {
            table: table.clone(),
            cached_snapshot: Some(Arc::clone(&snapshot)),
            objects: Arc::clone(&objects),
            hot_files: Vec::new(),
            context: exact_stats_context(tenant_a),
            table_name: "bifrost.traces.spans".to_owned(),
            live: None,
        })
        .await
        .expect("provider");
        let planned = provider
            .planned_files(&ctx.state(), &[])
            .await
            .expect("planned_files");
        assert_eq!(planned.kept.len(), 1);
        drop(planned);

        let cached_opened = super::super::vortex_scan::try_get_cached_vortex_file(
            metadata_cache,
            &rel_path,
            tenant_a,
            u64::try_from(size_bytes).expect("size u64"),
        )
        .expect("metadata_cache must hold opened Vortex file for tenant_a");
        cached_opened.attach_prepared_index(Arc::clone(&charged_entry_b1));
        assert!(
            std::ptr::eq(
                cached_opened
                    .prepared_index()
                    .expect("attached prepared index")
                    .value(),
                charged_entry_b1.value(),
            ),
            "metadata_cache entry must point to the exact charged PreparedFileIndex"
        );
        drop(cached_opened);

        // Clear `immutable_file_cache` so Branch 1 proves `metadata_cache` alone
        // supplies the shared charged entry.
        file_cache.clear();
        assert!(
            file_cache.get_prepared_index(&key_a).is_none(),
            "immutable_file_cache must be empty before testing metadata_cache branch"
        );

        let (branch1_plans, branch1_allocs) =
            super::super::fused::test_support::count_thread_allocation_stats(|| {
                (0..REPEATED_SCANS)
                    .map(|_| build_scan(tenant_a))
                    .collect::<Vec<_>>()
            });
        for plan in &branch1_plans {
            let evidence = extract_single_sort_evidence(plan);
            let idx = evidence
                .prepared_index
                .as_ref()
                .expect("metadata_cache branch must attach PreparedFileIndex");
            assert!(
                std::ptr::eq(idx.as_index(), charged_entry_b1.value()),
                "metadata_cache branch must share pointer-identical PreparedFileIndex"
            );
            assert!(
                std::ptr::eq(
                    idx.columns.as_ptr(),
                    charged_entry_b1.value().columns.as_ptr(),
                ),
                "metadata_cache branch must not copy PreparedColumnStats vec"
            );
            assert!(
                std::ptr::eq(
                    idx.columns[0].granules.as_ptr(),
                    charged_entry_b1.value().columns[0].granules.as_ptr(),
                ),
                "metadata_cache branch must not copy GranuleStats vec"
            );
        }
        assert!(
            branch1_allocs.allocated_bytes < index_retained_bytes / 4,
            "metadata_cache branch must perform 0 PreparedFileIndex deep copies across {REPEATED_SCANS} scans: allocated={} vs single_index={index_retained_bytes}",
            branch1_allocs.allocated_bytes
        );

        // Tenant separation on Branch 1: tenant_b must NOT resolve tenant_a's
        // prepared index from `metadata_cache`.
        let tenant_b_branch1_plan = build_scan(tenant_b);
        let tenant_b_branch1_ev = extract_single_sort_evidence(&tenant_b_branch1_plan);
        assert!(
            tenant_b_branch1_ev.prepared_index.is_none(),
            "tenant_b must not resolve tenant_a's PreparedFileIndex via metadata_cache"
        );
    }
}
