//! Sizes an Oracle scan: how many partitions it runs with, from the bytes it
//! reads.
//!
//! One module owns every rule the sizing uses, so the Oracle leader, the
//! Scribe listing that reports live bytes, and the Scribe follower that
//! executes the live leaf cannot disagree:
//!
//! - [`OraclePartitioning`](crate::resources::partitioning::OraclePartitioning)
//!   turns the pod's CPU and scanned bytes into a partition count; the Oracle
//!   and Scribe handles reach it through their resources.
//! - [`ScanScope`] names the columns and filters one scan reads, and
//!   `ScanScope::covers` is the one rule for which columns count.
//! - `BatchPruning` rules out whole batches and files by their
//!   recorded bounds.
//! - `ScanSizer` is the one measure of the bytes a scan reads, on every
//!   tier: memtable batches, staged runs, hot files, and published files.

use std::sync::Arc;

use arrow::array::RecordBatch;
use datafusion::common::Statistics;
use datafusion::common::stats::Precision;
use datafusion::functions_aggregate::min_max::{MaxAccumulator, MinAccumulator};
use datafusion::logical_expr::Accumulator as _;

use crate::resources::partitioning::ORACLE_PARTITION_SCAN_BYTES;

/// Process-wide `DataFusion` default session state and matching task context
/// (default function registry), built once on first use; holds no tables and
/// never changes.
static DEFAULT_SESSION: std::sync::LazyLock<(
    datafusion::execution::SessionState,
    datafusion::execution::TaskContext,
)> = std::sync::LazyLock::new(|| {
    let state = datafusion::execution::SessionStateBuilder::new()
        .with_default_features()
        .build();
    let functions = datafusion::execution::TaskContext::from(&state);
    (state, functions)
});

/// Returns the process-wide default-featured `DataFusion` [`SessionState`]
/// template shared by Oracle planning and wire-scope decoding.
///
/// The returned state holds no tables and is never mutated; callers clone it
/// and install their own [`SessionConfig`](datafusion::execution::context::SessionConfig)
/// and catalog list.
#[must_use]
pub fn default_session_state() -> &'static datafusion::execution::SessionState {
    &DEFAULT_SESSION.0
}

/// Returns the default function registry as a [`TaskContext`](datafusion::execution::TaskContext),
/// derived from [`default_session_state`] so wire decoding and Oracle share
/// one process-wide initialization.
#[must_use]
pub fn default_task_context() -> &'static datafusion::execution::TaskContext {
    &DEFAULT_SESSION.1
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
#[derive(Debug, Clone, Default, PartialEq, Eq)]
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
    /// Conjuncts decode against `DataFusion`'s default function registry, the
    /// one Oracle plans with; one that does not decode is dropped.
    #[must_use]
    pub fn from_wire(columns: Vec<String>, filters: &[Vec<u8>]) -> Self {
        use datafusion_proto::bytes::Serializeable as _;
        let filters = filters
            .iter()
            .filter_map(|bytes| {
                datafusion::logical_expr::Expr::from_bytes_with_ctx(bytes, default_task_context())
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
    pub fn covers(&self, column: &str) -> bool {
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
pub struct ScanSizer<'scope> {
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
    pub fn new(scope: &'scope ScanScope, schema: &arrow::datatypes::SchemaRef) -> Self {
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
    pub const fn has_pruning(&self) -> bool {
        self.pruning.is_some()
    }

    /// Returns the distinct column names referenced by the sizer's planned
    /// filters.
    ///
    /// Used alongside [`crate::vortex::evidence::VortexFileSizingSummary::needs_split_pruning`]
    /// to skip per-file `LayoutReader` construction on single-zone files whose
    /// predicates do not reference any Bloom or Variant column.
    #[must_use]
    pub fn filter_columns(&self) -> Vec<String> {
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
    pub fn prunes_column(&self, column: &str) -> bool {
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
    pub fn keep_with(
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
    pub fn keep(
        &self,
        statistics: &[Arc<datafusion::common::Statistics>],
        units: usize,
    ) -> Vec<bool> {
        self.pruning.as_ref().map_or_else(
            || vec![true; units],
            |pruning| pruning.keep(statistics, units),
        )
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
    pub fn size_vortex_file_with_summary_sync(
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
                kept_row_ranges: None,
                kept_row_ranges_pruned_rows: 0,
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
                kept_row_ranges: None,
                kept_row_ranges_pruned_rows: 0,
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
                        kept_row_ranges: None,
                        kept_row_ranges_pruned_rows: 0,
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
            kept_row_ranges: None,
            kept_row_ranges_pruned_rows: 0,
            fell_back,
        }
    }

    /// Sizes and prunes one Vortex file using its precomputed
    /// [`VortexFileSizingSummary`] and pre-converted Vortex `filter`,
    /// running `split_pruning_evaluation` only after `VortexFile::can_prune`
    /// keeps the file.
    ///
    /// `file` serves only resident segments. When the predicate needs evidence
    /// that is not resident, `cold` is called once and sizing continues on the
    /// views it returns, so a cold request reads exactly the predicate's zones
    /// and applicable Blooms and leaves them cached for the scan.
    pub async fn size_vortex_file_with_summary(
        &self,
        file: &vortex::file::VortexFile,
        cold: impl FnOnce() -> Option<ColdSizingEvidence>,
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
                kept_row_ranges: None,
                kept_row_ranges_pruned_rows: 0,
                fell_back: false,
            };
        }
        let (kept, pruned_by, kept_row_ranges, fell_back) = self
            .kept_rows_and_cause_with_filter(file, cold, filter)
            .await;
        if kept == 0 {
            return VortexFileSizing {
                size: ScanSize {
                    bytes: 0,
                    row_groups: 0,
                },
                compressed_bytes: 0,
                keep: false,
                pruned_by: pruned_by.or(Some(FilePrunedBy::Statistics)),
                kept_row_ranges: None,
                kept_row_ranges_pruned_rows: 0,
                fell_back,
            };
        }
        let kept_row_ranges_pruned_rows = kept_row_ranges.as_deref().map_or(0, |ranges| {
            let retained = ranges
                .iter()
                .map(|r| r.end.saturating_sub(r.start))
                .fold(0_u64, u64::saturating_add);
            rows.saturating_sub(retained)
        });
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
            kept_row_ranges,
            kept_row_ranges_pruned_rows,
            fell_back,
        }
    }

    /// Evaluates file-level statistics and zone-map/Bloom split pruning using
    /// the already-converted Vortex `filter`, returning
    /// `(kept_rows, pruned_by, partial_kept_row_ranges, fell_back)`.
    ///
    /// Resident evidence in `file` answers alone when it suffices. Otherwise
    /// the views from `cold` acquire the rest: zones of every predicate column
    /// first, and Blooms only while those zones keep a row, because one
    /// column's zones may exclude a file another column's Bloom would be read
    /// for. Zones that cannot be acquired end the evaluation. Any remaining error keeps every row and reports a fallback.
    async fn kept_rows_and_cause_with_filter(
        &self,
        file: &vortex::file::VortexFile,
        cold: impl FnOnce() -> Option<ColdSizingEvidence>,
        filter: &vortex::expr::Expression,
    ) -> (
        u64,
        Option<FilePrunedBy>,
        Option<Vec<std::ops::Range<u64>>>,
        bool,
    ) {
        let rows = file.row_count();
        let mut kept = evaluate_kept_rows(file, filter).await;
        if let Err(error) = &kept
            && crate::vortex::evidence::is_optional_segment_unavailable(error)
            && let Some(evidence) = cold()
        {
            kept = evaluate_kept_rows(&evidence.zones, filter).await;
            if matches!(kept, Ok((rows, _, _)) if rows > 0) {
                kept = evaluate_kept_rows(&evidence.zones_and_blooms, filter).await;
            }
        }
        match kept {
            Ok((kept, cause, kept_ranges)) => (
                u64::try_from(kept).unwrap_or(rows),
                cause,
                kept_ranges,
                false,
            ),
            Err(error) => {
                record_fallback(SizingFallback::UnreadFooter, &error.to_string());
                (rows, None, None, true)
            }
        }
    }

    /// The scope's planned filters as one Vortex filter, through `converter`,
    /// or `None` when no conjunct converts. A conjunct that does not convert
    /// is dropped, recorded as [`SizingFallback::DroppedConjunct`].
    #[must_use]
    pub fn vortex_filter_with_converter(
        &self,
        converter: &dyn vortex_datafusion::convert::ExpressionConverter,
    ) -> Option<vortex::expr::Expression> {
        let predicate = self.pruning.as_ref()?.predicate();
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

    /// The scope's planned filters as one Vortex filter, through the
    /// expression converter the Bifrost Vortex scan uses, or `None` when no
    /// conjunct converts. A conjunct that does not convert is dropped,
    /// recorded as [`SizingFallback::DroppedConjunct`].
    #[cfg(test)]
    #[must_use]
    pub fn vortex_filter(
        &self,
        session: &vortex::session::VortexSession,
    ) -> Option<vortex::expr::Expression> {
        let converter = crate::vortex::variant::get::expression_converter(session);
        self.vortex_filter_with_converter(converter.as_ref())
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
    pub fn batch_bytes(&self, statistics: &[Arc<datafusion::common::Statistics>]) -> u64 {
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

/// Views of one file that acquire the predicate evidence sizing found missing.
///
/// Both read through the node's caches, so evidence one view acquires is
/// resident for the other and for the scan.
pub struct ColdSizingEvidence {
    /// Acquires zone maps and treats every Bloom that is not resident as
    /// absent.
    pub zones: vortex::file::VortexFile,
    /// Acquires zone maps and Blooms.
    pub zones_and_blooms: vortex::file::VortexFile,
}

/// Rows a filter leaves in one file, what ruled the file out when none are
/// left, and the surviving row ranges worth scheduling by.
type KeptRows = (
    usize,
    Option<FilePrunedBy>,
    Option<Vec<std::ops::Range<u64>>>,
);

/// Evaluates `filter` over `file`'s statistics, then its zone maps and Blooms,
/// reading whatever `file`'s segment source serves.
///
/// # Errors
///
/// Returns the Vortex error raised binding the filter or reading evidence.
async fn evaluate_kept_rows(
    file: &vortex::file::VortexFile,
    filter: &vortex::expr::Expression,
) -> vortex::error::VortexResult<KeptRows> {
    if file.can_prune(filter)? {
        return Ok((0, Some(FilePrunedBy::Statistics), None));
    }
    let rows = usize::try_from(file.row_count()).map_err(vortex::error::VortexError::external)?;
    let usage = Arc::new(vortex::layout::scan::metrics::ScanUsage::default());
    let mask = file
        .layout_reader()?
        .split_pruning_evaluation(
            &(0..file.row_count()),
            &filter.bind(file.dtype())?,
            vortex::mask::Mask::new_true(rows),
            Some(&usage),
        )?
        .await?;
    let count = mask.true_count();
    let cause = (count == 0).then(|| {
        if usage.snapshot().splits_pruned_bloom > 0 {
            FilePrunedBy::Bloom
        } else {
            FilePrunedBy::Statistics
        }
    });
    Ok((count, cause, compact_kept_row_ranges(&mask, rows)))
}

/// What a scan of some files reads: decoded bytes and the kept splits/row
/// groups they lie in.
///
/// The row groups / splits are the unit the scan's own pruning reports, so
/// Oracle counts them beside the scan's to show where sizing kept more than
/// the scan read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanSize {
    /// Uncompressed bytes of the covered column chunks.
    pub bytes: u64,
    /// Row groups or splits the filters could not rule out.
    pub row_groups: u64,
}

/// Mechanism that ruled out an entire Vortex file during single-pass sizing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilePrunedBy {
    /// File-level or zone-map statistics ruled out every row.
    Statistics,
    /// Statistics kept rows, and the Bloom filter alone ruled them all out.
    Bloom,
}

/// Maximum disjoint surviving row ranges retained per file for
/// `VortexAccessPlan` repartitioning. Beyond this threshold, scattered
/// zone-map slices either collapse to their bounding envelope (if selective)
/// or fall back to full-file scheduling so `VortexSource::repartitioned` never
/// explodes one file into hundreds of separate `VortexOpener::open` calls.
const MAX_RETAINED_PRUNED_ROW_RANGES: usize = 8;

/// Compacts a partial split-pruning `mask` over `total_rows` into conservative
/// surviving physical row ranges worth attaching to a `VortexAccessPlan`, or
/// `None` when pruning eliminated less than 25% of the file or left scattered
/// ranges spanning more than 75% of the file.
///
/// Exact split pruning still runs inside `VortexOpener` for every file; this
/// retains row-range geometry only when narrowing the scan plan meaningfully
/// improves multi-core work balance without fragmenting file opens.
fn compact_kept_row_ranges(
    mask: &vortex::mask::Mask,
    total_rows: usize,
) -> Option<Vec<std::ops::Range<u64>>> {
    let count = mask.true_count();
    if count == 0 || count >= total_rows {
        return None;
    }
    let vortex::mask::AllOr::Some(slices) = mask.slices() else {
        return None;
    };
    if slices.is_empty() {
        return None;
    }
    let max_kept = total_rows.saturating_mul(3);
    if slices.len() <= MAX_RETAINED_PRUNED_ROW_RANGES {
        if count.saturating_mul(4) > max_kept {
            return None;
        }
        return Some(
            slices
                .iter()
                .map(|&(s, e)| (s as u64)..(e as u64))
                .collect(),
        );
    }
    let start = slices.first()?.0;
    let end = slices.last()?.1;
    let span = end.saturating_sub(start);
    if span == 0 || span.saturating_mul(4) > max_kept {
        return None;
    }
    Some(std::iter::once((start as u64)..(end as u64)).collect())
}

/// Result of sizing and pruning one Vortex file in a single pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VortexFileSizing {
    /// Estimated uncompressed bytes and kept split count for this file.
    pub size: ScanSize,
    /// Projected compressed segment bytes for this surviving file (not scaled
    /// by the surviving-row fraction, since compressed sizes vary across
    /// pruning regions), used to gate `RangeCache` admission.
    pub compressed_bytes: u64,
    /// Whether this file has at least one surviving row (or could not be
    /// pruned because its footer or filter segments were unavailable).
    pub keep: bool,
    /// Mechanism that ruled out this file when `keep == false`.
    pub pruned_by: Option<FilePrunedBy>,
    /// Conservative surviving physical row ranges when zone-map/Bloom split
    /// pruning eliminated part (but not all) of this file without fallback;
    /// `None` when the entire file survived, was fully pruned, or fell back.
    pub kept_row_ranges: Option<Vec<std::ops::Range<u64>>>,
    /// Rows outside `kept_row_ranges` that pre-pruning excluded before
    /// `VortexOpener` runs, so scan metrics can report exact
    /// `page_index_rows_pruned` without double-counting interior rows.
    pub kept_row_ranges_pruned_rows: u64,
    /// Whether sizing fell back because a footer or cached segment was
    /// unavailable (used by callers to discard a cold `LayoutReader`).
    pub fell_back: bool,
}

impl ScanSize {
    /// Adds `other` into this size, saturating.
    #[must_use]
    pub const fn plus(self, other: Self) -> Self {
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
    pub fn try_new(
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
    pub fn fully_matching(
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
    pub const fn predicate(&self) -> &datafusion::physical_optimizer::pruning::PruningPredicate {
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
    pub fn keep(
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
    pub fn keep_with(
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

/// Computes one append batch's exact row count, every column's byte size,
/// and primitive-column bounds.
///
/// This is the one producer of memtable batch statistics, at append and at
/// replay; projection and the follower carry them unchanged.
///
/// Each column's byte size is its Arrow data, sliced to the batch, as
/// [`arrow::array::ArrayData::get_slice_memory_size`] counts it: the decoded
/// bytes a scan of that column reads, independent of how many columns share
/// one received allocation. Recorded once here, it lets
/// [`ScanSizer::batch_bytes`] size every query by adding
/// numbers. A size Arrow cannot compute stays unknown, which sizing counts
/// as a fallback.
///
/// Only primitive columns (integers, floats, decimals, dates, times,
/// timestamps) get a minimum and maximum: they cost one vectorized pass at
/// insert, which a live read then saves on every query that can rule the
/// batch out. Other columns, and a primitive column whose bound cannot be
/// computed, stay unknown, which never prunes.
pub fn batch_statistics(batch: &RecordBatch) -> Arc<Statistics> {
    let mut statistics = Statistics::new_unknown(batch.schema_ref());
    statistics.num_rows = Precision::Exact(batch.num_rows());
    for (column, bounds) in batch
        .columns()
        .iter()
        .zip(statistics.column_statistics.iter_mut())
    {
        bounds.null_count = Precision::Exact(column.null_count());
        if let Ok(bytes) = column.to_data().get_slice_memory_size() {
            bounds.byte_size = Precision::Exact(bytes);
        }
        if !column.data_type().is_primitive() {
            continue;
        }
        let values = std::slice::from_ref(column);
        let min = MinAccumulator::try_new(column.data_type())
            .and_then(|mut min| min.update_batch(values).and_then(|()| min.evaluate()));
        let max = MaxAccumulator::try_new(column.data_type())
            .and_then(|mut max| max.update_batch(values).and_then(|()| max.evaluate()));
        if let (Ok(min), Ok(max)) = (min, max) {
            bounds.min_value = Precision::Exact(min);
            bounds.max_value = Precision::Exact(max);
        }
    }
    Arc::new(statistics)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{Array as _, RecordBatch, TimestampNanosecondArray};
    use arrow::datatypes::{Field, Schema};
    use datafusion::common::pruning::{PrunableStatistics, PruningStatistics as _};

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
            batch_statistics(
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

    /// Routes Vortex sizing through the exact production summary dispatch used
    /// by `OracleTableProvider::scan_size`: computes `VortexFileSizingSummary`
    /// once from `file.footer()`, checks `needs_split_pruning`, and dispatches
    /// to either `size_vortex_file_with_summary` or
    /// `size_vortex_file_with_summary_sync`.
    async fn size_via_production_summary(
        sizer: &ScanSizer<'_>,
        file: Option<&vortex::file::VortexFile>,
        on_disk: u64,
    ) -> VortexFileSizing {
        let summary =
            file.map(|f| crate::vortex::evidence::VortexFileSizingSummary::from_footer(f.footer()));
        let vortex_filter = if sizer.has_pruning() {
            file.and_then(|f| sizer.vortex_filter(f.session()))
        } else {
            None
        };
        let filter_columns = if vortex_filter.is_some() {
            sizer.filter_columns()
        } else {
            Vec::new()
        };
        match (file, summary.as_ref(), vortex_filter.as_ref()) {
            (Some(file), Some(summary), Some(filter))
                if summary.needs_split_pruning(&filter_columns) =>
            {
                sizer
                    .size_vortex_file_with_summary(file, || None, summary, filter, on_disk)
                    .await
            }
            (file, summary, filter) => {
                sizer.size_vortex_file_with_summary_sync(file, summary, filter, on_disk)
            }
        }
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
            size_via_production_summary(&ScanSizer::new(&scope, &schema), Some(&file), 7)
                .await
                .size
        };
        let everything = size_via_production_summary(
            &ScanSizer::new(&ScanScope::default(), &schema),
            Some(&file),
            7,
        )
        .await
        .size;
        let ids = size(&["id"]).await;
        let payloads = size(&["payload"]).await;
        assert!(ids.bytes > 0 && payloads.bytes > ids.bytes);
        assert_eq!(everything.bytes, ids.bytes + payloads.bytes);
        assert_eq!(
            size_via_production_summary(&ScanSizer::new(&ScanScope::default(), &schema), None, 7)
                .await
                .size,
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
            size_via_production_summary(
                &ScanSizer::new(&everything, &schema),
                Some(&file),
                compressed
            )
            .await
            .size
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
            size_via_production_summary(
                &ScanSizer::new(&ids_over, &schema),
                Some(&file),
                compressed
            )
            .await
            .size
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
            size_via_production_summary(
                &ScanSizer::new(&qualified, &schema),
                Some(&file),
                compressed
            )
            .await
            .size
            .bytes,
            chunk("id"),
            "a plan's table-qualified filter prunes as the scan's own does"
        );

        assert_cold_evidence_sizes_alike(
            &file,
            &ScanSizer::new(&ids_over, &schema),
            compressed,
            chunk("id"),
        )
        .await;
    }

    /// Asserts that a handle without its zones sizes as the resident `file`
    /// does once the cold boundary supplies them, and keeps every row of its
    /// two chunks when that boundary supplies none.
    ///
    /// # Panics
    ///
    /// Panics when a resident file asks for cold evidence, or a size differs.
    async fn assert_cold_evidence_sizes_alike(
        file: &vortex::file::VortexFile,
        sizer: &ScanSizer<'_>,
        compressed: u64,
        kept: u64,
    ) {
        let summary = crate::vortex::evidence::VortexFileSizingSummary::from_footer(file.footer());
        let filter = sizer.vortex_filter(file.session()).expect("filter");
        let unread = file.clone().with_segment_source(Arc::new(NothingResident));
        let supplied = std::cell::Cell::new(0);
        let supply = || {
            supplied.set(supplied.get() + 1);
            Some(ColdSizingEvidence {
                zones: file.clone(),
                zones_and_blooms: file.clone(),
            })
        };
        let warm = sizer
            .size_vortex_file_with_summary(file, supply, &summary, &filter, compressed)
            .await;
        assert_eq!((warm.size.bytes, supplied.get()), (kept, 0));
        let cold = sizer
            .size_vortex_file_with_summary(&unread, supply, &summary, &filter, compressed)
            .await;
        assert_eq!((cold, supplied.get()), (warm, 1));
        let unknown = sizer
            .size_vortex_file_with_summary(&unread, || None, &summary, &filter, compressed)
            .await;
        assert!(unknown.fell_back && unknown.keep);
        assert_eq!(unknown.size.bytes, 2 * kept);
    }

    /// A segment source with nothing cached and no permission to read.
    struct NothingResident;

    impl vortex::layout::segments::SegmentSource for NothingResident {
        fn request(
            &self,
            id: vortex::layout::segments::SegmentId,
        ) -> vortex::layout::segments::SegmentFuture {
            let error = crate::vortex::evidence::OptionalSegmentUnavailable::not_cached(*id);
            Box::pin(async move { Err(vortex::error::VortexError::external(error)) })
        }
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
            batch_statistics(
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
        // A staged run's exact bounds for the inclusive 10..=20 microsecond
        // interval, widened to the nanoseconds it covers.
        let mut staged = datafusion::common::Statistics::new_unknown(&schema);
        let instant_bound = |nanos| {
            datafusion::common::stats::Precision::Exact(
                datafusion::scalar::ScalarValue::TimestampNanosecond(
                    Some(nanos),
                    Some(iceberg::arrow::UTC_TIME_ZONE.into()),
                ),
            )
        };
        staged.column_statistics[0].min_value = instant_bound(10_000);
        staged.column_statistics[0].max_value = instant_bound(20_999);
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

    /// Single-pass production summary sizing returns `keep = false` with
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
        let kept = size_via_production_summary(
            &ScanSizer::new(&matching, &schema),
            Some(&file),
            compressed,
        )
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
        let bloom_pruned = size_via_production_summary(
            &ScanSizer::new(&bloom_absent, &schema),
            Some(&file),
            compressed,
        )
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
        let view_pruned = size_via_production_summary(
            &ScanSizer::new(&view_absent, &view_schema),
            Some(&file),
            compressed,
        )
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
        let stats_pruned = size_via_production_summary(
            &ScanSizer::new(&stats_absent, &schema),
            Some(&file),
            compressed,
        )
        .await;
        assert!(!stats_pruned.keep, "out-of-range filter must drop file");
        assert_eq!(stats_pruned.size.bytes, 0);
        assert_eq!(stats_pruned.compressed_bytes, 0);
        assert_eq!(stats_pruned.pruned_by, Some(FilePrunedBy::Statistics));
    }

    /// Filtered production summary sizing keeps the full projected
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
        let sized =
            size_via_production_summary(&ScanSizer::new(&scope, &schema), Some(&file), on_disk)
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

    /// Split-pruning parity on `Chunked` layouts of single-zone children.
    mod chunked_split_pruning {
        use std::sync::Arc;

        use arrow::array::{ArrayRef, RecordBatch, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use wyrd_spec::DataTenantId;

        use crate::vortex::tests::{open, write_sealed};

        /// Schema of the `id` / `payload` sizing fixtures.
        fn id_payload_schema() -> Arc<Schema> {
            let field_with_id = |name: &str, data_type: DataType, id: i32| {
                Field::new(name, data_type, false).with_metadata(std::collections::HashMap::from([
                    (
                        crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
                        id.to_string(),
                    ),
                ]))
            };
            Arc::new(Schema::new(vec![
                field_with_id("id", DataType::Int64, 1),
                field_with_id("payload", DataType::Utf8, 2),
            ]))
        }

        /// Ten rows of `id = start..start + 10` with a constant 32-byte payload.
        ///
        /// # Panics
        /// Panics when the batch does not match `schema`.
        fn id_payload_batch(schema: &Arc<Schema>, start: i64) -> RecordBatch {
            use arrow::array::Int64Array;

            RecordBatch::try_new(
                Arc::clone(schema),
                vec![
                    Arc::new(Int64Array::from_iter_values(start..(start + 10))) as ArrayRef,
                    Arc::new(StringArray::from_iter_values(
                        (0..10).map(|_| "p".repeat(32)),
                    )) as ArrayRef,
                ],
            )
            .expect("batch")
        }

        /// Writes two 10-row chunks (`id` in `[0, 10)` and `[100, 110)`) as a
        /// `Chunked` layout whose children are each a single-zone `Zoned` layout.
        ///
        /// # Panics
        /// Panics when the chunks cannot be imported or the file cannot be written.
        async fn write_chunked_single_zone_file(schema: &Arc<Schema>) -> Vec<u8> {
            use vortex::VortexSessionDefault as _;
            use vortex::array::IntoArray as _;
            use vortex::array::arrays::ChunkedArray;
            use vortex::arrow::ArrowSessionExt as _;
            use vortex::file::WriteOptionsSessionExt as _;
            use vortex::layout::LayoutStrategy;
            use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
            use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
            use vortex::layout::layouts::table::TableStrategy;
            use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};
            use vortex::session::VortexSession;

            let make_batch = |start: i64| id_payload_batch(schema, start);
            let session = VortexSession::default();
            let chunk0 = session
                .arrow()
                .from_arrow_record_batch(make_batch(0), schema)
                .expect("chunk0");
            let chunk1 = session
                .arrow()
                .from_arrow_record_batch(make_batch(100), schema)
                .expect("chunk1");
            let dtype = chunk0.dtype().clone();
            let chunked = ChunkedArray::try_new(vec![chunk0, chunk1], dtype)
                .expect("chunked")
                .into_array();

            // Each chunk has 10 rows and Zoned block_size=1024, so every Zoned
            // node has exactly 1 zone, yet the enclosing Chunked layout has 2
            // independently prunable children with disjoint bounds ([0..10], [100..110]).
            let zoned_one = ZonedStrategy::new(
                FlatLayoutStrategy::default(),
                FlatLayoutStrategy::default(),
                ZonedLayoutOptions {
                    block_size: std::num::NonZeroUsize::new(1024).expect("nonzero"),
                    ..ZonedLayoutOptions::default()
                },
            );
            let col_strategy: Arc<dyn LayoutStrategy> =
                Arc::new(ChunkedLayoutStrategy::new(zoned_one));
            let strategy = TableStrategy::new(Arc::clone(&col_strategy), col_strategy);
            let mut bytes = Vec::new();
            session
                .write_options()
                .with_strategy(Arc::new(strategy))
                .write(&mut bytes, chunked.to_array_stream())
                .await
                .expect("write chunked single-zone file");
            bytes
        }

        /// A `Chunked` column whose children are each a single-zone `Zoned` layout
        /// with disjoint bounds has multiple independently prunable child ranges:
        /// `VortexFileSizingSummary::needs_split_pruning` must return `true` and
        /// production sizing must match `split_pruning_evaluation` (counting only
        /// the surviving child), whereas a genuine single-zone file skips split
        /// pruning on non-Bloom, non-Variant columns.
        ///
        /// # Panics
        ///
        /// Panics if writing/opening the Vortex fixture fails or if sizing diverges
        /// from split pruning.
        #[tokio::test]
        async fn chunked_single_zone_children_require_split_pruning_and_match_split_evaluation() {
            use datafusion::logical_expr::{col, lit};

            let schema = id_payload_schema();
            let make_batch = |start: i64| id_payload_batch(&schema, start);
            let bytes = write_chunked_single_zone_file(&schema).await;
            let on_disk = u64::try_from(bytes.len()).expect("len");
            let file = open(bytes);

            let summary =
                crate::vortex::evidence::VortexFileSizingSummary::from_footer(file.footer());
            assert!(
                summary.needs_split_pruning(&["id".to_owned()]),
                "Chunked column with 2 one-zone children must require split pruning"
            );

            let scope = super::super::ScanScope {
                columns: vec!["id".to_owned()],
                filters: vec![col("id").gt_eq(lit(100_i64))],
            };
            let sizer = super::super::ScanSizer::new(&scope, &schema);
            let filter = sizer
                .vortex_filter(file.session())
                .expect("convertible vortex filter");
            let split_sized = sizer
                .size_vortex_file_with_summary(&file, || None, &summary, &filter, on_disk)
                .await;
            let production_sized = if summary.needs_split_pruning(&sizer.filter_columns()) {
                sizer
                    .size_vortex_file_with_summary(&file, || None, &summary, &filter, on_disk)
                    .await
            } else {
                sizer.size_vortex_file_with_summary_sync(
                    Some(&file),
                    Some(&summary),
                    Some(&filter),
                    on_disk,
                )
            };
            assert_eq!(
                production_sized.size, split_sized.size,
                "production sizing must match split pruning on multi-child Chunked columns"
            );
            let full_id_bytes = crate::vortex::evidence::column_bytes(file.footer(), |c| c == "id");
            assert_eq!(
                production_sized.size.bytes,
                full_id_bytes / 2,
                "only the second chunk (10 of 20 rows) should survive id >= 100"
            );
            assert_eq!(
                production_sized.kept_row_ranges.as_deref(),
                Some(std::slice::from_ref(&(10..20))),
                "partial split pruning must retain exact conservative surviving row ranges"
            );
            assert_eq!(
                production_sized.kept_row_ranges_pruned_rows, 10,
                "exterior rows excluded by kept_row_ranges must be accounted for page_index_rows_pruned"
            );

            // Contrast with a genuine single-zone file: non-Bloom/non-Variant skips
            // split pruning, while Bloom still requires it.
            let single_batch = make_batch(0);
            let single_file = open(write_sealed(
                &single_batch,
                &["payload"],
                DataTenantId::new_v7(),
            ));
            let single_summary =
                crate::vortex::evidence::VortexFileSizingSummary::from_footer(single_file.footer());
            assert!(
                !single_summary.needs_split_pruning(&["id".to_owned()]),
                "genuine single-zone plain column should use synchronous can_prune"
            );
            assert!(
                single_summary.needs_split_pruning(&["payload".to_owned()]),
                "Bloom column must still require split pruning"
            );
        }
    }

    /// An append batch's bounds are exact for a primitive column and unknown
    /// for any other, so a string predicate never prunes on a guess.
    ///
    /// # Panics
    ///
    /// Panics when a bound or the row count differs from the batch.
    #[test]
    fn batch_statistics_bound_primitive_columns_only() {
        use arrow::array::Int64Array;
        use arrow::datatypes::DataType;
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("payload", DataType::Utf8, false),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int64Array::from(vec![7, 3, 9])),
                Arc::new(arrow::array::StringArray::from(vec!["a", "b", "c"])),
            ],
        )
        .expect("bounds fixture batch");

        let statistics = batch_statistics(&batch);

        let id = &statistics.column_statistics[0];
        let payload = &statistics.column_statistics[1];
        assert_eq!(statistics.num_rows, Precision::Exact(3));
        assert_eq!(
            id.min_value,
            Precision::Exact(datafusion::common::ScalarValue::Int64(Some(3)))
        );
        assert_eq!(
            id.max_value,
            Precision::Exact(datafusion::common::ScalarValue::Int64(Some(9)))
        );
        assert_eq!(payload.min_value, Precision::Absent);
        assert_eq!(payload.null_count, Precision::Exact(0));
    }

    /// `compact_kept_row_ranges` preserves selective compact masks, drops
    /// weakly-pruned (>75% kept) masks, collapses selective fragmented masks
    /// (>8 ranges confined to <=75%) into one bounding span, and drops
    /// scattered fragmented masks spanning >75% of the file.
    #[test]
    fn compact_kept_row_ranges_bounds_fragmentation_and_selectivity() {
        let total = 1_000_usize;

        // 1. Selective few-range mask (<=8 ranges, 30% kept) -> exact ranges preserved.
        let selective = vortex::mask::Mask::from_slices(total, vec![(100, 250), (500, 650)]);
        assert_eq!(
            compact_kept_row_ranges(&selective, total),
            Some(vec![100..250, 500..650])
        );

        // 2. Weakly-pruned mask (85% kept across 2 ranges) -> None (avoid split overhead).
        let weak = vortex::mask::Mask::from_slices(total, vec![(0, 400), (550, 1_000)]);
        assert_eq!(compact_kept_row_ranges(&weak, total), None);

        // 3. Fragmented mask (>8 ranges) confined to <=75% span -> single bounding span.
        let confined_slices: Vec<(usize, usize)> =
            (0..12).map(|i| (100 + i * 40, 120 + i * 40)).collect();
        let confined = vortex::mask::Mask::from_slices(total, confined_slices);
        assert_eq!(
            compact_kept_row_ranges(&confined, total),
            Some(std::iter::once(100..560).collect())
        );

        // 4. Fragmented mask (>8 ranges) scattered across >75% of the file -> None.
        let scattered_slices: Vec<(usize, usize)> =
            (0..12).map(|i| (i * 80, i * 80 + 20)).collect();
        let scattered = vortex::mask::Mask::from_slices(total, scattered_slices);
        assert_eq!(compact_kept_row_ranges(&scattered, total), None);
    }
}
