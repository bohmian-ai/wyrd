//! Sizes an Oracle scan: how many partitions it runs with, from the bytes it
//! reads.
//!
//! One module owns every rule the sizing uses, so the Oracle leader, the
//! Scribe listing that reports live bytes, and the Scribe follower that
//! executes the live leaf cannot disagree:
//!
//! - [`OraclePartitioning`] turns the pod's CPU and scanned bytes into a
//!   partition count; the Oracle and Scribe handles reach it through their
//!   resources.
//! - [`ScanScope`] names the columns and filters one scan reads, and
//!   `ScanScope::covers` is the one rule for which columns count.
//! - `BatchPruning` rules out whole batches and files by their
//!   recorded bounds.
//! - `ScanSizer` is the one measure of the bytes a scan reads, on every
//!   tier: memtable batches, staged runs, hot files, and published files.

use std::sync::Arc;

use num_traits::ToPrimitive;

use crate::resources::BifrostResourceError;

/// Fewest execution partitions any admitted Oracle query receives.
///
/// A single partition removes intra-query parallelism entirely, so even a one-core pod
/// plans two.
pub const ORACLE_MIN_TARGET_PARTITIONS: usize = 2;

/// Computes the `DataFusion` target partitions for one Oracle session.
///
/// A fully local scan runs one
/// partition per core because it has no IO latency to hide, and each remote
/// byte raises that linearly toward four partitions per core so remote reads
/// overlap. The pinned file count plays no part here; a Parquet leaf splits
/// its files by byte range into these partitions, capped at the row groups
/// left after file pruning when their footers are known. Memory plays no
/// part: the query's limit bounds only what the partitions may hold.
///
/// # Errors
///
/// Returns [`BifrostResourceError::InvalidPlan`] for zero CPU or non-finite or
/// out-of-range locality, and an overflow error for checked `cpu * 4` overflow.
pub fn oracle_target_partitions(
    effective_cpu: usize,
    local_ratio: f64,
) -> Result<usize, BifrostResourceError> {
    if effective_cpu == 0 || !local_ratio.is_finite() || !(0.0..=1.0).contains(&local_ratio) {
        return Err(BifrostResourceError::InvalidPlan {
            detail: "Oracle partition inputs must have positive CPU and locality in [0, 1]"
                .to_owned(),
        });
    }
    let query_threads = effective_cpu
        .checked_mul(4)
        .ok_or_else(crate::resources::accounting_overflow)?;
    let remote_span = query_threads - effective_cpu;
    let remote_partitions = remote_span
        .to_f64()
        .map(|span| (span * (1.0 - local_ratio)).trunc())
        .and_then(|partitions| partitions.to_usize())
        .ok_or_else(crate::resources::accounting_overflow)?;
    let partitions = effective_cpu
        .checked_add(remote_partitions)
        .ok_or_else(crate::resources::accounting_overflow)?;
    Ok(partitions.max(ORACLE_MIN_TARGET_PARTITIONS))
}

/// Default scanned bytes that earn one Oracle execution partition.
///
/// The same order as `ClickHouse`'s 24 MiB minimum for a concurrent read, and
/// between `DataFusion`'s 10 MiB file-split minimum and Trino's 32–64 MiB
/// splits: below it, a partition's fixed per-query cost (task, repartition
/// buffers, metrics) outweighs the decode work it takes over. Deployments
/// override it through
/// [`BifrostResourcePolicy::oracle_partition_scan_bytes`](crate::resources::BifrostResourcePolicy::oracle_partition_scan_bytes).
pub const ORACLE_PARTITION_SCAN_BYTES: u64 = 24 * 1024 * 1024;

/// The one owner of how many partitions an Oracle query, or the live
/// fragment it dispatches, executes with.
///
/// Resolved once from the pod's [`ResourcePlan`](crate::resources::ResourcePlan) and shared by the Oracle
/// leader and the Scribe follower, so both size by the same CPU cap and the
/// same bytes per partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OraclePartitioning {
    /// The pod's effective CPU, which caps a query's partitions.
    effective_cpu: usize,
    /// Scanned bytes that earn one partition; always positive.
    scan_bytes_per_partition: u64,
}

impl OraclePartitioning {
    /// Builds the sizing for a pod of `effective_cpu` cores where every
    /// `scan_bytes_per_partition` scanned bytes earn one partition.
    ///
    /// [`ResourcePlan::oracle_partitioning`](crate::resources::ResourcePlan::oracle_partitioning) is the production constructor;
    /// focused tests that compose no resource plan call this directly.
    #[must_use]
    pub(crate) const fn new(effective_cpu: usize, scan_bytes_per_partition: u64) -> Self {
        Self {
            effective_cpu,
            scan_bytes_per_partition,
        }
    }

    /// Returns the most partitions a query plans with for input of
    /// `local_ratio` locality; see [`oracle_target_partitions`].
    ///
    /// # Errors
    ///
    /// Returns [`BifrostResourceError::InvalidPlan`] for zero CPU or locality
    /// outside `[0, 1]`, and an overflow error for an unrepresentable CPU
    /// count.
    pub fn target_partitions(&self, local_ratio: f64) -> Result<usize, BifrostResourceError> {
        oracle_target_partitions(self.effective_cpu, local_ratio)
    }

    /// Returns the partitions a scan of `scan_bytes` earns, at least one and
    /// at most `cap`.
    ///
    /// One partition per `scan_bytes_per_partition` started: a point lookup
    /// or small aggregate runs as one stream with no fan-out, and a scan large
    /// enough to keep every core busy keeps `cap`. One partition also leaves
    /// the distributed planner no exchange to cut, so a small scan stays
    /// local.
    #[must_use]
    pub fn scan_partitions(&self, scan_bytes: u64, cap: usize) -> usize {
        let chunks = scan_bytes.div_ceil(self.scan_bytes_per_partition);
        usize::try_from(chunks)
            .unwrap_or(usize::MAX)
            .clamp(1, cap.max(1))
    }
}

/// What one scan reads from a table: the columns it projects and the filter
/// conjuncts that reach it.
///
/// Oracle builds it from the optimized logical plan and sizes the scan's
/// published bytes from cached Parquet footers with it; the Scribe listing
/// receives it over the private RPC and reports the live bytes it reads. Both
/// prune by `pruning` and count columns by `covers`. It is a
/// hint for sizing a plan, never for answering it: a conjunct that cannot be
/// planned is dropped, which can only keep more bytes.
#[derive(Debug, Clone, Default)]
pub struct ScanScope {
    /// Columns the query reads; empty means every column.
    pub columns: Vec<String>,
    /// Filter conjuncts the query applies to this table.
    pub filters: Vec<datafusion::logical_expr::Expr>,
}

impl ScanScope {
    /// Encodes the scope for the private listing RPC.
    ///
    /// Each conjunct is encoded alone with `datafusion-proto`, so one that
    /// cannot be serialized drops out instead of discarding the rest.
    #[must_use]
    pub fn to_wire(&self) -> (Vec<String>, Vec<Vec<u8>>) {
        use datafusion_proto::bytes::Serializeable as _;
        let filters = self
            .filters
            .iter()
            .filter_map(|filter| filter.to_bytes().ok().map(|bytes| bytes.to_vec()))
            .collect();
        (self.columns.clone(), filters)
    }

    /// Decodes a scope received on the private listing RPC.
    ///
    /// Conjuncts decode against Oracle's default function registry; one that
    /// does not decode is dropped.
    #[must_use]
    pub fn from_wire(columns: Vec<String>, filters: &[Vec<u8>]) -> Self {
        let filters = filters
            .iter()
            .filter_map(|bytes| {
                crate::oracle::session::OracleSessionTemplate::shared()
                    .decode_expr(bytes)
                    .ok()
            })
            .collect();
        Self { columns, filters }
    }

    /// Plans this scope's filters as a batch pruning over `schema`, or `None`
    /// when no conjunct plans against it.
    ///
    /// Each conjunct is planned alone, so a conjunct naming a column `schema`
    /// lacks drops out, recorded as [`SizingFallback::DroppedConjunct`], and
    /// the rest still prune. A logical plan qualifies its
    /// columns with the table name and `schema` is unqualified, so each
    /// conjunct's columns are unqualified first.
    #[must_use]
    fn pruning(&self, schema: &arrow::datatypes::SchemaRef) -> Option<BatchPruning> {
        let df_schema = datafusion::common::DFSchema::try_from(Arc::clone(schema)).ok()?;
        let props = datafusion::execution::context::ExecutionProps::new();
        let planning =
            datafusion::logical_expr::physical_planning_context::PhysicalPlanningContext::default();
        let conjuncts: Vec<_> = self
            .filters
            .iter()
            .filter_map(|filter| {
                datafusion::physical_expr::create_physical_expr(
                    &datafusion::logical_expr::expr_rewriter::unnormalize_col(filter.clone()),
                    &df_schema,
                    &props,
                    &planning,
                )
                .inspect_err(|error| {
                    record_fallback(SizingFallback::DroppedConjunct, &error.to_string());
                })
                .ok()
            })
            .collect();
        if conjuncts.is_empty() {
            return None;
        }
        BatchPruning::try_new(
            schema,
            datafusion::physical_expr::utils::conjunction(conjuncts),
        )
    }

    /// Returns whether the query reads `column`; an empty scope reads every
    /// column.
    ///
    /// This is the one column rule for scan sizing: [`ScanSizer`] counts a
    /// Parquet column chunk whose top-level column is covered, and a memtable
    /// batch's covered columns.
    #[must_use]
    pub(crate) fn covers(&self, column: &str) -> bool {
        self.columns.is_empty() || self.columns.iter().any(|name| name == column)
    }
}

/// The one owner of how many bytes a scan reads, on every tier.
///
/// A scan reads units, each with recorded bounds: a memtable batch, or a
/// whole Vortex staged run, hot file, or published file. The sizer
/// plans the scope's filters once, drops every unit the bounds rule out, and
/// counts the covered columns of the rest in decoded bytes: a batch column's
/// Arrow data, recorded once when Scribe appends it, and a column chunk's
/// uncompressed size. Decoded, because a
/// partition's work is decoding, so one partition size means the same work
/// on every tier. Oracle sizes published and hot files with it, the Scribe
/// listing its memtable batches and staged runs, and the Scribe follower its
/// memtable leaf.
pub(crate) struct ScanSizer<'scope> {
    /// Columns and filters of the scan being sized.
    scope: &'scope ScanScope,
    /// The scope's filters planned once against the table schema.
    pruning: Option<BatchPruning>,
    /// Indexes of the sized schema's columns the scope covers, in the order
    /// a memtable batch's column statistics are recorded.
    covered: Vec<usize>,
}

impl<'scope> ScanSizer<'scope> {
    /// Plans `scope`'s filters against `schema`, the schema the sized batches
    /// or files were written under.
    #[must_use]
    pub(crate) fn new(scope: &'scope ScanScope, schema: &arrow::datatypes::SchemaRef) -> Self {
        Self {
            scope,
            pruning: scope.pruning(schema),
            covered: schema
                .fields()
                .iter()
                .enumerate()
                .filter(|(_, field)| scope.covers(field.name()))
                .map(|(index, _)| index)
                .collect(),
        }
    }

    /// Returns whether this sizer has any planned pruning predicate.
    #[must_use]
    pub(crate) const fn has_pruning(&self) -> bool {
        self.pruning.is_some()
    }

    /// Returns the distinct column names referenced by the sizer's planned
    /// filters.
    ///
    /// Used alongside [`crate::vortex::evidence::VortexFileSizingSummary::needs_split_pruning`]
    /// to skip per-file `LayoutReader` construction on single-zone files whose
    /// predicates do not reference any Bloom or Variant column.
    #[must_use]
    pub(crate) fn filter_columns(&self) -> Vec<String> {
        if !self.has_pruning() {
            return Vec::new();
        }
        let mut cols = Vec::new();
        for filter in &self.scope.filters {
            for col in filter.column_refs() {
                let name = col.name();
                if !cols.iter().any(|existing: &String| existing == name) {
                    cols.push(name.to_owned());
                }
            }
        }
        cols
    }

    /// Returns whether the sizer's planned filters reference `column`.
    ///
    /// Callers whose file-level statistics only carry bounds on one column
    /// (such as the table's time column) use this to skip per-file statistics
    /// construction when no filter can prune on that column.
    #[must_use]
    pub(crate) fn prunes_column(&self, column: &str) -> bool {
        self.pruning.is_some()
            && self
                .scope
                .filters
                .iter()
                .any(|filter| filter.column_refs().iter().any(|col| col.name() == column))
    }

    /// Returns, per container of `statistics`, whether its bounds leave it
    /// possibly matching the sizer's filters.
    #[must_use]
    pub(crate) fn keep_with(
        &self,
        statistics: &impl datafusion::common::pruning::PruningStatistics,
    ) -> Vec<bool> {
        self.pruning.as_ref().map_or_else(
            || vec![true; statistics.num_containers()],
            |pruning| pruning.keep_with(statistics),
        )
    }

    /// Returns, per unit of `units` many, whether its recorded `statistics`
    /// leave it possibly matching the scope's filters.
    ///
    /// A unit is a memtable batch or a whole file with its declared bounds;
    /// no plannable filter, or statistics not index-aligned with the units,
    /// keeps every unit.
    #[must_use]
    pub(crate) fn keep(
        &self,
        statistics: &[Arc<datafusion::common::Statistics>],
        units: usize,
    ) -> Vec<bool> {
        self.pruning.as_ref().map_or_else(
            || vec![true; units],
            |pruning| pruning.keep(statistics, units),
        )
    }

    /// Returns the size of one Vortex file: the uncompressed bytes its
    /// footer records for the scope's columns, scaled to the rows the
    /// scope's filters leave, or `on_disk` bytes when its footer could not be
    /// read, recorded as [`SizingFallback::UnreadFooter`].
    ///
    /// The filters prune as the scan's own do: the footer's file statistics
    /// rule out the whole file, then the zone maps and Bloom filters rule out
    /// blocks, read through `file`'s segment source. The kept bytes are each
    /// covered column's uncompressed bytes times the kept rows over the file's
    /// rows. The scan reports an unreadable file itself; sizing it by its whole
    /// size only keeps more bytes.
    #[cfg(test)]
    pub(crate) async fn file_size(
        &self,
        file: Option<&vortex::file::VortexFile>,
        on_disk: u64,
    ) -> ScanSize {
        self.size_vortex_file(file, on_disk).await.size
    }

    /// Synchronously sizes one Vortex file using its precomputed
    /// [`VortexFileSizingSummary`] and optional pre-converted Vortex `filter`.
    ///
    /// Used for unfiltered scans, files with no convertible Vortex predicate,
    /// and single-zone files whose filter touches no Bloom or Variant column
    /// (where `VortexFile::can_prune` has identical pruning power to
    /// `split_pruning_evaluation`). Performs zero `LayoutReader` allocations,
    /// zero `RangeCache` lookups, zero footer tree walks, and zero async polls.
    #[must_use]
    pub(crate) fn size_vortex_file_with_summary_sync(
        &self,
        file: Option<&vortex::file::VortexFile>,
        summary: Option<&crate::vortex::evidence::VortexFileSizingSummary>,
        filter: Option<&vortex::expr::Expression>,
        on_disk: u64,
    ) -> VortexFileSizing {
        let (Some(file), Some(summary)) = (file, summary) else {
            record_fallback(SizingFallback::UnreadFooter, "footer not cached");
            return VortexFileSizing {
                size: ScanSize {
                    bytes: on_disk,
                    row_groups: 0,
                },
                compressed_bytes: on_disk,
                keep: true,
                pruned_by: None,
                fell_back: true,
            };
        };
        let rows = summary.row_count();
        if rows == 0 {
            return VortexFileSizing {
                size: ScanSize {
                    bytes: 0,
                    row_groups: 0,
                },
                compressed_bytes: 0,
                keep: false,
                pruned_by: Some(FilePrunedBy::Statistics),
                fell_back: false,
            };
        }
        let mut fell_back = false;
        if let Some(filter) = filter {
            match file.can_prune(filter) {
                Ok(true) => {
                    return VortexFileSizing {
                        size: ScanSize {
                            bytes: 0,
                            row_groups: 0,
                        },
                        compressed_bytes: 0,
                        keep: false,
                        pruned_by: Some(FilePrunedBy::Statistics),
                        fell_back: false,
                    };
                }
                Ok(false) => {}
                Err(error) => {
                    record_fallback(SizingFallback::UnreadFooter, &error.to_string());
                    fell_back = true;
                }
            }
        }
        let all_columns = self.scope.columns.is_empty();
        let total_bytes = summary.uncompressed_bytes(all_columns, |name| self.scope.covers(name));
        let compressed_bytes =
            summary.compressed_bytes(all_columns, on_disk, |name| self.scope.covers(name));
        let kept_splits = total_bytes.div_ceil(ORACLE_PARTITION_SCAN_BYTES).max(1);
        VortexFileSizing {
            size: ScanSize {
                bytes: total_bytes,
                row_groups: kept_splits,
            },
            compressed_bytes,
            keep: true,
            pruned_by: None,
            fell_back,
        }
    }

    /// Sizes and prunes one Vortex file using its precomputed
    /// [`VortexFileSizingSummary`] and pre-converted Vortex `filter`,
    /// running `split_pruning_evaluation` only after `VortexFile::can_prune`
    /// keeps the file.
    pub(crate) async fn size_vortex_file_with_summary(
        &self,
        file: &vortex::file::VortexFile,
        summary: &crate::vortex::evidence::VortexFileSizingSummary,
        filter: &vortex::expr::Expression,
        on_disk: u64,
    ) -> VortexFileSizing {
        let rows = summary.row_count();
        if rows == 0 {
            return VortexFileSizing {
                size: ScanSize {
                    bytes: 0,
                    row_groups: 0,
                },
                compressed_bytes: 0,
                keep: false,
                pruned_by: Some(FilePrunedBy::Statistics),
                fell_back: false,
            };
        }
        let (kept, pruned_by, fell_back) = self.kept_rows_and_cause_with_filter(file, filter).await;
        if kept == 0 {
            return VortexFileSizing {
                size: ScanSize {
                    bytes: 0,
                    row_groups: 0,
                },
                compressed_bytes: 0,
                keep: false,
                pruned_by: pruned_by.or(Some(FilePrunedBy::Statistics)),
                fell_back,
            };
        }
        let all_columns = self.scope.columns.is_empty();
        let total_bytes = summary.uncompressed_bytes(all_columns, |name| self.scope.covers(name));
        let compressed_bytes =
            summary.compressed_bytes(all_columns, on_disk, |name| self.scope.covers(name));
        let bytes = u64::try_from(u128::from(total_bytes) * u128::from(kept) / u128::from(rows))
            .unwrap_or(u64::MAX);
        let kept_splits = bytes.div_ceil(ORACLE_PARTITION_SCAN_BYTES).max(1);
        VortexFileSizing {
            size: ScanSize {
                bytes,
                row_groups: kept_splits,
            },
            compressed_bytes,
            keep: true,
            pruned_by: None,
            fell_back,
        }
    }

    /// Synchronously sizes one Vortex file when no filter pruning applies.
    ///
    /// Avoids building a `LayoutReader` or spawning async futures on
    /// unfiltered scans (for example, `LIMIT` or full-table aggregate queries).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn size_vortex_file_unfiltered(
        &self,
        file: Option<&vortex::file::VortexFile>,
        on_disk: u64,
    ) -> VortexFileSizing {
        let Some(file) = file else {
            record_fallback(SizingFallback::UnreadFooter, "footer not cached");
            return VortexFileSizing {
                size: ScanSize {
                    bytes: on_disk,
                    row_groups: 0,
                },
                compressed_bytes: on_disk,
                keep: true,
                pruned_by: None,
                fell_back: true,
            };
        };
        let rows = file.row_count();
        if rows == 0 {
            return VortexFileSizing {
                size: ScanSize {
                    bytes: 0,
                    row_groups: 0,
                },
                compressed_bytes: 0,
                keep: false,
                pruned_by: Some(FilePrunedBy::Statistics),
                fell_back: false,
            };
        }
        let total_bytes =
            crate::vortex::evidence::column_bytes(file.footer(), |name| self.scope.covers(name));
        let compressed_bytes = if self.scope.columns.is_empty() {
            on_disk
        } else {
            crate::vortex::evidence::compressed_column_bytes(file.footer(), |name| {
                self.scope.covers(name)
            })
        };
        let kept_splits = total_bytes.div_ceil(ORACLE_PARTITION_SCAN_BYTES).max(1);
        VortexFileSizing {
            size: ScanSize {
                bytes: total_bytes,
                row_groups: kept_splits,
            },
            compressed_bytes,
            keep: true,
            pruned_by: None,
            fell_back: false,
        }
    }

    /// Sizes and prunes one Vortex file in a single pass, returning its
    /// estimated [`ScanSize`] (with kept split count in `row_groups`), its
    /// projected compressed segment bytes for `RangeCache` admission, and
    /// whether the file has any surviving rows.
    ///
    /// `file.layout_reader()` is constructed lazily only when a pushable Vortex
    /// predicate exists and file-level statistics (`file.can_prune`) do not
    /// already drop the file, avoiding per-query `LayoutReader` allocation on
    /// unfiltered or file-pruned scans.
    #[cfg(test)]
    pub(crate) async fn size_vortex_file(
        &self,
        file: Option<&vortex::file::VortexFile>,
        on_disk: u64,
    ) -> VortexFileSizing {
        if !self.has_pruning() {
            return self.size_vortex_file_unfiltered(file, on_disk);
        }
        let Some(file) = file else {
            record_fallback(SizingFallback::UnreadFooter, "footer not cached");
            return VortexFileSizing {
                size: ScanSize {
                    bytes: on_disk,
                    row_groups: 0,
                },
                compressed_bytes: on_disk,
                keep: true,
                pruned_by: None,
                fell_back: true,
            };
        };
        let rows = file.row_count();
        if rows == 0 {
            return VortexFileSizing {
                size: ScanSize {
                    bytes: 0,
                    row_groups: 0,
                },
                compressed_bytes: 0,
                keep: false,
                pruned_by: Some(FilePrunedBy::Statistics),
                fell_back: false,
            };
        }
        let (kept, pruned_by, fell_back) = self.kept_rows_and_cause(file).await;
        if kept == 0 {
            return VortexFileSizing {
                size: ScanSize {
                    bytes: 0,
                    row_groups: 0,
                },
                compressed_bytes: 0,
                keep: false,
                pruned_by: pruned_by.or(Some(FilePrunedBy::Statistics)),
                fell_back,
            };
        }
        let total_bytes =
            crate::vortex::evidence::column_bytes(file.footer(), |name| self.scope.covers(name));
        // Keep the full projected compressed total for every surviving file
        // rather than scaling by `kept / rows`: compressed segment sizes can
        // vary sharply across equally populated pruning regions, so scaling by
        // the surviving-row fraction would underestimate `RangeCache` working
        // set size when a dense region survives.
        let compressed_bytes = if self.scope.columns.is_empty() {
            on_disk
        } else {
            crate::vortex::evidence::compressed_column_bytes(file.footer(), |name| {
                self.scope.covers(name)
            })
        };
        let bytes = u64::try_from(u128::from(total_bytes) * u128::from(kept) / u128::from(rows))
            .unwrap_or(u64::MAX);
        let kept_splits = bytes.div_ceil(ORACLE_PARTITION_SCAN_BYTES).max(1);
        VortexFileSizing {
            size: ScanSize {
                bytes,
                row_groups: kept_splits,
            },
            compressed_bytes,
            keep: true,
            pruned_by: None,
            fell_back,
        }
    }

    /// Returns how many of `file`'s rows the scope's filters leave, whether
    /// statistics or Bloom alone ruled the file out when zero rows survive,
    /// and whether sizing fell back due to an unread or uncached segment.
    #[cfg(test)]
    async fn kept_rows_and_cause(
        &self,
        file: &vortex::file::VortexFile,
    ) -> (u64, Option<FilePrunedBy>, bool) {
        let rows = file.row_count();
        let Some(filter) = self.vortex_filter(file.session()) else {
            return (rows, None, false);
        };
        self.kept_rows_and_cause_with_filter(file, &filter).await
    }

    /// Evaluates file-level statistics and zone-map/Bloom split pruning on
    /// `file` using the already-converted Vortex `filter`.
    async fn kept_rows_and_cause_with_filter(
        &self,
        file: &vortex::file::VortexFile,
        filter: &vortex::expr::Expression,
    ) -> (u64, Option<FilePrunedBy>, bool) {
        let rows = file.row_count();
        let kept = async {
            if file.can_prune(filter)? {
                return Ok((0_usize, Some(FilePrunedBy::Statistics)));
            }
            let rows_usize = usize::try_from(rows).map_err(vortex::error::VortexError::external)?;
            let reader = file.layout_reader()?;
            let usage = Arc::new(vortex::layout::scan::metrics::ScanUsage::default());
            let mask = reader
                .split_pruning_evaluation(
                    &(0..file.row_count()),
                    &filter.bind(file.dtype())?,
                    vortex::mask::Mask::new_true(rows_usize),
                    Some(&usage),
                )?
                .await?;
            let count = mask.true_count();
            let cause = if count == 0 {
                if usage.snapshot().splits_pruned_bloom > 0 {
                    Some(FilePrunedBy::Bloom)
                } else {
                    Some(FilePrunedBy::Statistics)
                }
            } else {
                None
            };
            Ok::<_, vortex::error::VortexError>((count, cause))
        };
        match kept.await {
            Ok((kept, cause)) => (u64::try_from(kept).unwrap_or(rows), cause, false),
            Err(error) => {
                record_fallback(SizingFallback::UnreadFooter, &error.to_string());
                (rows, None, true)
            }
        }
    }

    /// The scope's planned filters as one Vortex filter, through the
    /// expression converter the Bifrost Vortex scan uses, or `None` when no
    /// conjunct converts. A conjunct that does not convert is dropped,
    /// recorded as [`SizingFallback::DroppedConjunct`].
    #[must_use]
    pub(crate) fn vortex_filter(
        &self,
        session: &vortex::session::VortexSession,
    ) -> Option<vortex::expr::Expression> {
        let predicate = self.pruning.as_ref()?.predicate();
        let converter = crate::vortex::variant::get::expression_converter(session);
        vortex::expr::and_collect(
            datafusion::physical_expr::split_conjunction(predicate.orig_expr())
                .into_iter()
                .filter_map(|conjunct| {
                    converter
                        .try_convert(conjunct, predicate.schema())
                        .inspect_err(|error| {
                            record_fallback(SizingFallback::DroppedConjunct, &error.to_string());
                        })
                        .ok()
                        .flatten()
                        .or_else(|| {
                            record_fallback(SizingFallback::DroppedConjunct, "not native");
                            None
                        })
                }),
        )
    }

    /// Returns the decoded bytes of the scope's columns in the memtable
    /// batches whose recorded `statistics` the filters cannot rule out.
    ///
    /// `statistics` holds one entry per batch, as Scribe records them on
    /// append with each column's [`ColumnStatistics::byte_size`], so sizing
    /// sums stored numbers and never walks a batch. [`Self::keep`] decides
    /// which batches count. A covered column without a recorded size counts
    /// nothing and is recorded as [`SizingFallback::UnsizedColumn`].
    ///
    /// [`ColumnStatistics::byte_size`]: datafusion::common::ColumnStatistics::byte_size
    #[must_use]
    pub(crate) fn batch_bytes(&self, statistics: &[Arc<datafusion::common::Statistics>]) -> u64 {
        statistics
            .iter()
            .zip(self.keep(statistics, statistics.len()))
            .filter(|(_, keep)| *keep)
            .flat_map(|(batch, _)| {
                self.covered
                    .iter()
                    .map(|index| batch.column_statistics.get(*index))
            })
            .map(|column| {
                column
                    .and_then(|column| column.byte_size.get_value())
                    .map_or_else(
                        || {
                            record_fallback(SizingFallback::UnsizedColumn, "no recorded byte size");
                            0
                        },
                        |bytes| u64::try_from(*bytes).unwrap_or(u64::MAX),
                    )
            })
            .fold(0_u64, u64::saturating_add)
    }
}

/// What a scan of some files reads: decoded bytes and the kept splits/row
/// groups they lie in.
///
/// The row groups / splits are the unit the scan's own pruning reports, so
/// Oracle counts them beside the scan's to show where sizing kept more than
/// the scan read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ScanSize {
    /// Uncompressed bytes of the covered column chunks.
    pub(crate) bytes: u64,
    /// Row groups or splits the filters could not rule out.
    pub(crate) row_groups: u64,
}

/// Mechanism that ruled out an entire Vortex file during single-pass sizing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FilePrunedBy {
    /// File-level or zone-map statistics ruled out every row.
    Statistics,
    /// Statistics kept rows, and the Bloom filter alone ruled them all out.
    Bloom,
}

/// Result of sizing and pruning one Vortex file in a single pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct VortexFileSizing {
    /// Estimated uncompressed bytes and kept split count for this file.
    pub(crate) size: ScanSize,
    /// Projected compressed segment bytes for this surviving file (not scaled
    /// by the surviving-row fraction, since compressed sizes vary across
    /// pruning regions), used to gate `RangeCache` admission.
    pub(crate) compressed_bytes: u64,
    /// Whether this file has at least one surviving row (or could not be
    /// pruned because its footer or filter segments were unavailable).
    pub(crate) keep: bool,
    /// Mechanism that ruled out this file when `keep == false`.
    pub(crate) pruned_by: Option<FilePrunedBy>,
    /// Whether sizing fell back because a footer or cached segment was
    /// unavailable (used by callers to discard a cold `LayoutReader`).
    pub(crate) fell_back: bool,
}

impl ScanSize {
    /// Adds `other` into this size, saturating.
    #[must_use]
    pub(crate) const fn plus(self, other: Self) -> Self {
        Self {
            bytes: self.bytes.saturating_add(other.bytes),
            row_groups: self.row_groups.saturating_add(other.row_groups),
        }
    }
}

/// A point where sizing could not apply its rule, so its count differs from
/// what the scan reads.
///
/// Each one is silent in the answer, which stays exact, so it is counted in
/// `bifrost_scan_sizing_fallback_total{reason}` and logged at DEBUG with its
/// cause.
#[derive(Debug, Clone, Copy)]
enum SizingFallback {
    /// A filter conjunct did not plan against the sized schema, so it prunes
    /// nothing.
    DroppedConjunct,
    /// A Parquet file's footer was not read, so the file counts its size on
    /// disk.
    UnreadFooter,
    /// A memtable batch column has no recorded byte size, so it counts
    /// nothing.
    UnsizedColumn,
}

impl SizingFallback {
    /// Returns the metric label of this fallback.
    const fn label(self) -> &'static str {
        match self {
            Self::DroppedConjunct => "dropped_conjunct",
            Self::UnreadFooter => "unread_footer",
            Self::UnsizedColumn => "unsized_column",
        }
    }
}

/// Counts and logs one sizing `fallback` and its `cause`.
fn record_fallback(fallback: SizingFallback, cause: &str) {
    metrics::counter!("bifrost_scan_sizing_fallback_total", "reason" => fallback.label())
        .increment(1);
    tracing::debug!(reason = fallback.label(), cause, "scan sizing fell back");
}

/// A query predicate planned against a schema to rule out whole batches by
/// their recorded column bounds.
///
/// The one owner of bounds pruning for live data: the Scribe listing sizes a
/// query from the batches it keeps, and the Scribe follower's memtable leaf
/// reads exactly those batches. Parquet row groups prune with the same
/// [`PruningPredicate`](datafusion::physical_optimizer::pruning::PruningPredicate)
/// through [`Self::predicate`].
#[derive(Debug, Clone)]
pub struct BatchPruning(datafusion::physical_optimizer::pruning::PruningPredicate);

impl BatchPruning {
    /// Plans `predicate` against `schema`, or `None` when it does not plan
    /// as a pruning predicate.
    #[must_use]
    pub(crate) fn try_new(
        schema: &arrow::datatypes::SchemaRef,
        predicate: Arc<dyn datafusion::physical_expr::PhysicalExpr>,
    ) -> Option<Self> {
        datafusion::physical_optimizer::pruning::PruningPredicateBuilder::new()
            .with_file_schema(Arc::clone(schema))
            .try_build(predicate)
            .ok()
            .map(Self)
    }

    /// Returns, per batch of each partition of `partitions`, whether its
    /// bounds prove `filter` true on every row of a batch written under
    /// `schema`.
    ///
    /// The proof is planned once and applied to every partition.
    ///
    /// The filter's negation is pruned against the bounds: a batch the
    /// negation cannot match on any row matches the filter on all of them.
    /// That holds only under two-valued logic, so a batch qualifies only when
    /// every column the filter reads has an exact null count of zero, and
    /// [`negation`] accepts only comparisons of columns and non-null literals
    /// that cannot themselves produce a null. Anything else is evaluated row
    /// by row.
    #[must_use]
    pub(crate) fn fully_matching(
        schema: &arrow::datatypes::SchemaRef,
        filter: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
        partitions: &[Vec<Arc<datafusion::common::Statistics>>],
    ) -> Vec<Vec<bool>> {
        let Some(pruning) = negation(filter).and_then(|negated| Self::try_new(schema, negated))
        else {
            return partitions
                .iter()
                .map(|statistics| vec![false; statistics.len()])
                .collect();
        };
        let columns: Vec<usize> = datafusion::physical_expr::utils::collect_columns(filter)
            .iter()
            .map(datafusion::physical_expr::expressions::Column::index)
            .collect();
        partitions
            .iter()
            .map(|statistics| {
                pruning
                    .keep(statistics, statistics.len())
                    .into_iter()
                    .zip(statistics)
                    .map(|(negation_possible, bounds)| {
                        !negation_possible
                            && columns.iter().all(|column| {
                                bounds.column_statistics.get(*column).is_some_and(|bounds| {
                                    bounds.null_count
                                        == datafusion::common::stats::Precision::Exact(0)
                                })
                            })
                    })
                    .collect()
            })
            .collect()
    }

    /// Returns the planned predicate.
    #[must_use]
    pub(crate) const fn predicate(
        &self,
    ) -> &datafusion::physical_optimizer::pruning::PruningPredicate {
        &self.0
    }

    /// Returns, per batch of `batches` many, whether its `statistics` leave it
    /// possibly matching.
    ///
    /// Zero batches with zero aligned bounds reach the predicate like any
    /// other input and keep nothing. Bounds not index-aligned with the
    /// batches, as in a hand-built test generation, or bounds that cannot be
    /// evaluated keep every batch.
    #[must_use]
    pub(crate) fn keep(
        &self,
        statistics: &[Arc<datafusion::common::Statistics>],
        batches: usize,
    ) -> Vec<bool> {
        if statistics.len() != batches {
            return vec![true; batches];
        }
        self.keep_with(&datafusion::common::pruning::PrunableStatistics::new(
            statistics.to_vec(),
            Arc::clone(self.0.schema()),
        ))
    }

    /// Returns, per container of `statistics`, whether its bounds leave it
    /// possibly matching; bounds that cannot be evaluated keep every
    /// container.
    #[must_use]
    pub(crate) fn keep_with(
        &self,
        statistics: &impl datafusion::common::pruning::PruningStatistics,
    ) -> Vec<bool> {
        self.0
            .prune(statistics)
            .unwrap_or_else(|_| vec![true; statistics.num_containers()])
    }
}

/// Returns the logical negation of `filter`, or `None` when it is not a
/// combination of comparisons that negates exactly.
///
/// `AND` and `OR` negate by De Morgan's laws and a comparison by its
/// opposite operator. Each comparison side must be a column, a column cast,
/// or a non-null literal: those never produce a null from non-null input,
/// which [`BatchPruning::fully_matching`] requires of the columns themselves.
fn negation(
    filter: &Arc<dyn datafusion::physical_expr::PhysicalExpr>,
) -> Option<Arc<dyn datafusion::physical_expr::PhysicalExpr>> {
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::BinaryExpr;
    let binary = filter.downcast_ref::<BinaryExpr>()?;
    let operator = match binary.op() {
        Operator::And => Operator::Or,
        Operator::Or => Operator::And,
        comparison @ (Operator::Eq
        | Operator::NotEq
        | Operator::Lt
        | Operator::LtEq
        | Operator::Gt
        | Operator::GtEq) => {
            if !(null_free(binary.left()) && null_free(binary.right())) {
                return None;
            }
            return Some(Arc::new(BinaryExpr::new(
                Arc::clone(binary.left()),
                comparison.negate()?,
                Arc::clone(binary.right()),
            )));
        }
        _ => return None,
    };
    Some(Arc::new(BinaryExpr::new(
        negation(binary.left())?,
        operator,
        negation(binary.right())?,
    )))
}

/// Reports whether `side` is a column, a cast of a column, or a non-null
/// literal: a comparison operand that is null only where a column is.
fn null_free(side: &Arc<dyn datafusion::physical_expr::PhysicalExpr>) -> bool {
    use datafusion::physical_expr::expressions::{CastExpr, Column, Literal};
    if side.downcast_ref::<Column>().is_some() {
        return true;
    }
    if let Some(literal) = side.downcast_ref::<Literal>() {
        return !literal.value().is_null();
    }
    side.downcast_ref::<CastExpr>()
        .is_some_and(|cast| cast.expr().downcast_ref::<Column>().is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Array as _, RecordBatch, TimestampNanosecondArray};
    use arrow::datatypes::{Field, Schema};
    use datafusion::common::pruning::{PrunableStatistics, PruningStatistics as _};

    /// Partitions follow the CPU/locality tuples and ignore memory.
    #[test]
    fn oracle_partition_count_follows_cpu_and_locality() {
        assert_eq!(oracle_target_partitions(8, 0.0).expect("remote"), 32);
        assert_eq!(oracle_target_partitions(8, 0.5).expect("mixed"), 20);
        assert_eq!(oracle_target_partitions(8, 1.0).expect("local"), 8);
        assert!(oracle_target_partitions(usize::MAX, 0.0).is_err());
        assert!(oracle_target_partitions(0, 0.0).is_err());
        assert!(oracle_target_partitions(8, f64::NAN).is_err());
    }

    /// Every query keeps the minimum partition floor.
    #[test]
    fn partition_count_never_falls_below_the_floor() {
        assert_eq!(
            oracle_target_partitions(1, 1.0).expect("single-core local scan"),
            ORACLE_MIN_TARGET_PARTITIONS
        );
    }

    /// Memtable batches are sized by the column byte sizes Scribe records on
    /// append, summed over the covered columns of the batches the filters
    /// keep by their recorded bounds.
    ///
    /// # Panics
    ///
    /// Panics when a fixture batch cannot be built or a size differs from
    /// the Arrow data of the kept, covered columns.
    #[test]
    fn scan_sizer_counts_covered_columns_of_kept_batches() {
        use arrow::array::{Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use arrow::record_batch::RecordBatch;
        use datafusion::logical_expr::{col, lit};
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let statistics = |start: i64| {
            crate::scribe::memtable::batch_statistics(
                &RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![
                        Arc::new(Int64Array::from_iter_values(start..start + 100)),
                        Arc::new(StringArray::from_iter_values(
                            (0..100).map(|_| "x".repeat(64)),
                        )),
                    ],
                )
                .expect("batch"),
            )
        };
        let statistics = [statistics(0), statistics(100)];
        // 100 ids of 8 bytes; 101 offsets of 4 bytes and 100 values of 64.
        let (ids, payloads) = (800, 101 * 4 + 6_400);

        let everything = ScanScope::default();
        assert_eq!(
            ScanSizer::new(&everything, &schema).batch_bytes(&statistics),
            2 * (ids + payloads)
        );
        let ids_over_150 = ScanScope {
            columns: vec!["id".to_owned()],
            filters: vec![col("id").gt(lit(150_i64))],
        };
        assert_eq!(
            ScanSizer::new(&ids_over_150, &schema).batch_bytes(&statistics),
            ids
        );
    }

    /// A Vortex file is sized by the uncompressed bytes its footer records
    /// for the covered columns, and by its whole size when its footer was
    /// not read.
    ///
    /// # Panics
    ///
    /// Panics when the fixture cannot be written, a covered subset does not
    /// size below the whole file, or an unread footer is not sized on disk.
    #[tokio::test]
    async fn scan_sizer_counts_covered_vortex_columns() {
        use arrow::array::{Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use arrow::record_batch::RecordBatch;
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false).with_metadata(
                std::collections::HashMap::from([(
                    crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
                    "1".to_owned(),
                )]),
            ),
            Field::new("payload", DataType::Utf8, false).with_metadata(
                std::collections::HashMap::from([(
                    crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
                    "2".to_owned(),
                )]),
            ),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from_iter_values(0..200)),
                Arc::new(StringArray::from_iter_values(
                    (0..200).map(|_| "x".repeat(64)),
                )),
            ],
        )
        .expect("batch");
        let file = crate::vortex::tests::open(crate::vortex::tests::write_sealed(
            &batch,
            &[],
            wyrd_spec::DataTenantId::new_v7(),
        ));
        let size = async |columns: &[&str]| {
            let scope = ScanScope {
                columns: columns.iter().map(|name| (*name).to_owned()).collect(),
                filters: Vec::new(),
            };
            ScanSizer::new(&scope, &schema)
                .file_size(Some(&file), 7)
                .await
        };
        let everything = ScanSizer::new(&ScanScope::default(), &schema)
            .file_size(Some(&file), 7)
            .await;
        let ids = size(&["id"]).await;
        let payloads = size(&["payload"]).await;
        assert!(ids.bytes > 0 && payloads.bytes > ids.bytes);
        assert_eq!(everything.bytes, ids.bytes + payloads.bytes);
        assert_eq!(
            ScanSizer::new(&ScanScope::default(), &schema)
                .file_size(None, 7)
                .await,
            ScanSize {
                bytes: 7,
                row_groups: 0
            }
        );
    }

    /// A Vortex file is sized by the uncompressed bytes of the covered
    /// columns in the chunks the filters keep, never by compressed bytes.
    ///
    /// The fixture writes two 8,192-row chunks per column, ids 0..8192 then
    /// 8192..16384, the Vortex counterpart of two row groups.
    ///
    /// # Panics
    ///
    /// Panics when an unscoped scan is not the sum of all four uncompressed
    /// chunks, the fixture's payload chunks do not exceed its compressed
    /// size, or a bare or table-qualified `id > 8342` filter does not size to
    /// the second chunk's `id` bytes alone.
    #[tokio::test]
    async fn scan_sizer_counts_uncompressed_covered_kept_chunks() {
        use arrow::array::{Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use arrow::record_batch::RecordBatch;
        use datafusion::logical_expr::{col, lit};
        const CHUNK_ROWS: i64 = 8_192;
        let field = |name: &str, data_type: DataType, id: &str| {
            Field::new(name, data_type, false).with_metadata(std::collections::HashMap::from([(
                crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
                id.to_owned(),
            )]))
        };
        let schema = Arc::new(Schema::new(vec![
            field("id", DataType::Int64, "1"),
            field("payload", DataType::Utf8, "2"),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from_iter_values(0..2 * CHUNK_ROWS)),
                Arc::new(StringArray::from_iter_values(
                    (0..2 * CHUNK_ROWS).map(|row| format!("{row:0>64}")),
                )),
            ],
        )
        .expect("batch");
        let bytes =
            crate::vortex::tests::write_sealed(&batch, &[], wyrd_spec::DataTenantId::new_v7());
        let compressed = u64::try_from(bytes.len()).expect("size");
        let file = crate::vortex::tests::open(bytes);
        let footer = file.footer();
        // Both chunks of a column hold the same number of equally sized
        // values, so each is half the column's recorded uncompressed bytes.
        let column =
            |name: &str| crate::vortex::evidence::column_bytes(footer, |root| root == name);
        let chunk = |name: &str| column(name) / 2;
        assert_eq!(
            column("id"),
            u64::try_from(2 * CHUNK_ROWS * 8).expect("size")
        );

        let everything = ScanScope::default();
        assert_eq!(
            ScanSizer::new(&everything, &schema)
                .file_size(Some(&file), compressed)
                .await
                .bytes,
            2 * chunk("id") + 2 * chunk("payload")
        );
        assert!(2 * chunk("payload") > compressed);

        let threshold = CHUNK_ROWS + 150;
        let ids_over = ScanScope {
            columns: vec!["id".to_owned()],
            filters: vec![col("id").gt(lit(threshold))],
        };
        assert_eq!(
            ScanSizer::new(&ids_over, &schema)
                .file_size(Some(&file), compressed)
                .await
                .bytes,
            chunk("id")
        );

        let qualified = ScanScope {
            columns: vec!["id".to_owned()],
            filters: vec![
                datafusion::logical_expr::Expr::Column(datafusion::common::Column::new(
                    Some("bifrost.bifrost.events"),
                    "id",
                ))
                .gt(lit(threshold)),
            ],
        };
        assert_eq!(
            ScanSizer::new(&qualified, &schema)
                .file_size(Some(&file), compressed)
                .await
                .bytes,
            chunk("id"),
            "a plan's table-qualified filter prunes as the scan's own does"
        );
    }

    /// A nanosecond time predicate over the hot path's mixed container
    /// statistics prunes the known-disjoint containers and keeps the
    /// unknown ones.
    ///
    /// The containers are what live and staged reads hand pruning: exact
    /// `batch_statistics` bounds of a memory batch on either side of the
    /// window, an unknown batch, a batch whose bounds a capture filter made
    /// inexact, and a staged run's widened `set_time_bounds` bounds. The
    /// unknown and inexact containers must reach pruning as typed nulls, so
    /// the exact minima still form a typed array — the conversion that,
    /// when it fails, warns and discards every bound.
    ///
    /// # Panics
    /// Panics when the predicate does not plan, the minima are not a typed
    /// nanosecond array, or the keep mask differs.
    #[test]
    fn nanosecond_pruning_preserves_unknown_container_bounds() {
        let instant = arrow::datatypes::DataType::Timestamp(
            arrow::datatypes::TimeUnit::Nanosecond,
            Some(iceberg::arrow::UTC_TIME_ZONE.into()),
        );
        let schema = Arc::new(Schema::new(vec![Field::new(
            "start_time_unix_nano",
            instant.clone(),
            false,
        )]));
        let batch = |nanos: Vec<i64>| {
            crate::scribe::memtable::batch_statistics(
                &RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![Arc::new(
                        TimestampNanosecondArray::from(nanos)
                            .with_timezone(iceberg::arrow::UTC_TIME_ZONE),
                    )],
                )
                .expect("time batch"),
            )
        };
        let mut staged = datafusion::common::Statistics::new_unknown(&schema);
        crate::oracle::exec::set_time_bounds(&mut staged, &schema, "start_time_unix_nano", 10, 20);
        let statistics = vec![
            batch(vec![1_000, 2_000]),
            Arc::new(datafusion::common::Statistics::new_unknown(&schema)),
            Arc::new(batch(vec![5_000, 6_000]).as_ref().clone().to_inexact()),
            batch(vec![5_000, 6_000]),
            Arc::new(staged),
            batch(vec![90_000]),
        ];
        let context = datafusion::prelude::SessionContext::new();
        let df_schema =
            datafusion::common::DFSchema::try_from(Arc::clone(&schema)).expect("time schema");
        let predicate = context
            .create_physical_expr(
                context
                    .parse_sql_expr(
                        "start_time_unix_nano >= to_timestamp_nanos(4000) \
                         AND start_time_unix_nano < to_timestamp_nanos(8000)",
                        &df_schema,
                    )
                    .expect("window parses"),
                &df_schema,
            )
            .expect("window plans");

        let minima = PrunableStatistics::new(statistics.clone(), Arc::clone(&schema))
            .min_values(&datafusion::common::Column::from_name(
                "start_time_unix_nano",
            ))
            .expect("exact minima convert to one array");
        assert_eq!(
            minima.data_type(),
            &instant,
            "the minima keep the column type"
        );
        assert_eq!(
            (0..minima.len())
                .map(|container| minima.is_valid(container))
                .collect::<Vec<_>>(),
            [true, false, false, true, true, true],
            "only exact bounds are known"
        );
        assert_eq!(
            BatchPruning::try_new(&schema, predicate)
                .expect("the window is a pruning predicate")
                .keep(&statistics, statistics.len()),
            [false, true, true, true, false, false],
            "disjoint exact containers are pruned and unknown ones kept"
        );
    }

    /// Single-pass [`ScanSizer::size_vortex_file`] returns `keep = false` with
    /// exact [`FilePrunedBy::Bloom`] or [`FilePrunedBy::Statistics`] when
    /// filters rule out all rows, and `keep = true` with `row_groups >= 1`
    /// when rows survive.
    ///
    /// # Panics
    ///
    /// Panics if the fixture batch cannot be constructed or any pruning or
    /// sizing assertion fails.
    #[tokio::test]
    async fn scan_sizer_single_pass_pruning_reports_bloom_and_statistics_causes() {
        use arrow::array::{Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use datafusion::logical_expr::{col, lit};

        let field = |name: &str, data_type: DataType, id: &str| {
            Field::new(name, data_type, false).with_metadata(std::collections::HashMap::from([(
                crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
                id.to_owned(),
            )]))
        };
        let schema = Arc::new(Schema::new(vec![
            field("id", DataType::Int64, "1"),
            field("trace_id", DataType::Utf8, "2"),
        ]));
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(Int64Array::from_iter_values(0..100)),
                Arc::new(StringArray::from_iter_values(
                    (0..100).map(|i| format!("trace-{i:04}")),
                )),
            ],
        )
        .expect("batch");
        let bytes = crate::vortex::tests::write_sealed(
            &batch,
            &["trace_id"],
            wyrd_spec::DataTenantId::new_v7(),
        );
        let compressed = u64::try_from(bytes.len()).expect("size");
        let file = crate::vortex::tests::open(bytes);

        // Matching filter keeps the file with >= 1 split and compressed_bytes <= on_disk.
        let matching = ScanScope {
            columns: vec!["id".to_owned()],
            filters: vec![col("trace_id").eq(lit("trace-0042"))],
        };
        let kept = ScanSizer::new(&matching, &schema)
            .size_vortex_file(Some(&file), compressed)
            .await;
        assert!(kept.keep, "matching key must keep file");
        assert_eq!(kept.pruned_by, None);
        assert!(kept.size.row_groups >= 1);
        assert!(
            kept.compressed_bytes > 0 && kept.compressed_bytes < compressed,
            "projected compressed bytes ({}) must be positive and smaller than full file ({compressed})",
            kept.compressed_bytes
        );

        // Absent Bloom key within the min/max range ("trace-0050a" lies between
        // "trace-0000" and "trace-0099") is pruned by Bloom alone.
        let bloom_absent = ScanScope {
            columns: vec!["id".to_owned()],
            filters: vec![col("trace_id").eq(lit("trace-0050-absent"))],
        };
        let bloom_pruned = ScanSizer::new(&bloom_absent, &schema)
            .size_vortex_file(Some(&file), compressed)
            .await;
        assert!(!bloom_pruned.keep, "absent Bloom key must drop file");
        assert_eq!(bloom_pruned.size.bytes, 0);
        assert_eq!(bloom_pruned.compressed_bytes, 0);
        assert_eq!(bloom_pruned.size.row_groups, 0);
        assert_eq!(bloom_pruned.pruned_by, Some(FilePrunedBy::Bloom));

        // Also verify Utf8View logical schema (OracleTableProvider::physical_schema
        // promotes Utf8 -> Utf8View) prunes identically via Bloom.
        let view_schema = Arc::new(Schema::new(vec![
            field("id", DataType::Int64, "1"),
            field("trace_id", DataType::Utf8View, "2"),
        ]));
        let view_absent = ScanScope {
            columns: vec!["id".to_owned()],
            filters: vec![
                col("trace_id").eq(lit(datafusion::scalar::ScalarValue::Utf8View(Some(
                    "trace-0050-absent".to_owned(),
                )))),
            ],
        };
        let view_pruned = ScanSizer::new(&view_absent, &view_schema)
            .size_vortex_file(Some(&file), compressed)
            .await;
        assert!(
            !view_pruned.keep,
            "Utf8View absent Bloom key must drop file"
        );
        assert_eq!(view_pruned.pruned_by, Some(FilePrunedBy::Bloom));

        // Out-of-range id is pruned by statistics before Bloom.
        let stats_absent = ScanScope {
            columns: vec!["id".to_owned()],
            filters: vec![col("id").gt(lit(500_i64))],
        };
        let stats_pruned = ScanSizer::new(&stats_absent, &schema)
            .size_vortex_file(Some(&file), compressed)
            .await;
        assert!(!stats_pruned.keep, "out-of-range filter must drop file");
        assert_eq!(stats_pruned.size.bytes, 0);
        assert_eq!(stats_pruned.compressed_bytes, 0);
        assert_eq!(stats_pruned.pruned_by, Some(FilePrunedBy::Statistics));
    }

    /// Filtered [`ScanSizer::size_vortex_file`] keeps the full projected
    /// `compressed_bytes` for every surviving file while still scaling the
    /// decoded-row `size.bytes` estimate, so equally populated pruning regions
    /// with unequal compressed sizes never underestimate `compressed_bytes`.
    ///
    /// # Panics
    ///
    /// Panics if the multi-region Vortex fixture cannot be written or opened,
    /// or if the compressed-byte or decoded-byte assertions fail.
    #[tokio::test]
    async fn scan_sizer_filtered_compressed_bytes_does_not_scale_by_surviving_row_fraction() {
        use arrow::array::{Int64Array, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use datafusion::logical_expr::{col, lit};

        let field = |name: &str, data_type: DataType, id: &str| {
            Field::new(name, data_type, false).with_metadata(std::collections::HashMap::from([(
                crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
                id.to_owned(),
            )]))
        };
        let schema = Arc::new(Schema::new(vec![
            field("id", DataType::Int64, "1"),
            field("payload", DataType::Utf8, "2"),
        ]));

        // Two equally populated 64-row pruning regions:
        // - Region 0 (`id` in 0..64): trivial constant string `"a"` (tiny compressed size).
        // - Region 1 (`id` in 64..128): 256-byte high-entropy strings (nearly all of the
        //   compressed payload bytes).
        let region_rows: i64 = 64;
        let ids = Int64Array::from_iter_values(0..(region_rows * 2));
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next_ascii = || -> char {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let idx = u8::try_from((state >> 56) % 62).expect("mod 62 fits u8");
            match idx {
                0..=25 => (b'a' + idx) as char,
                26..=51 => (b'A' + (idx - 26)) as char,
                _ => (b'0' + (idx - 52)) as char,
            }
        };
        let payloads: Vec<String> = (0..(region_rows * 2))
            .map(|row| {
                if row < region_rows {
                    "a".to_owned()
                } else {
                    (0..256).map(|_| next_ascii()).collect()
                }
            })
            .collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(ids), Arc::new(StringArray::from(payloads))],
        )
        .expect("batch");

        let mut writer = crate::vortex::BifrostVortexWriter::try_new_with_options(
            Vec::new(),
            &schema,
            "tenant/table/unequal-regions.vortex",
            crate::vortex::VortexWriterOptions {
                row_block_size: Some(usize::try_from(region_rows).expect("region_rows fits usize")),
                ..Default::default()
            },
        )
        .expect("open vortex writer");
        writer.write(&batch).expect("write batch");
        let (_, _, bytes) = writer
            .finish(wyrd_spec::DataTenantId::new_v7(), None)
            .expect("finish vortex file");
        let on_disk = u64::try_from(bytes.len()).expect("size");
        let file = crate::vortex::tests::open(bytes);

        let full_projected_compressed =
            crate::vortex::evidence::compressed_column_bytes(file.footer(), |name| {
                name == "payload"
            });
        let full_projected_uncompressed =
            crate::vortex::evidence::column_bytes(file.footer(), |name| name == "payload");
        assert!(full_projected_compressed > 0);

        // Filter selects only Region 1 (half of the rows, almost all of the compressed bytes).
        let scope = ScanScope {
            columns: vec!["payload".to_owned()],
            filters: vec![col("id").gt_eq(lit(region_rows))],
        };
        let sized = ScanSizer::new(&scope, &schema)
            .size_vortex_file(Some(&file), on_disk)
            .await;

        assert!(sized.keep, "region 1 must survive filter");
        assert_eq!(
            sized.compressed_bytes, full_projected_compressed,
            "compressed_bytes must stay at full projected total rather than halving by surviving row fraction"
        );
        assert!(
            sized.size.bytes < full_projected_uncompressed,
            "decoded-row estimate ({}) must remain scaled separately from full uncompressed bytes ({full_projected_uncompressed})",
            sized.size.bytes
        );
    }
}
