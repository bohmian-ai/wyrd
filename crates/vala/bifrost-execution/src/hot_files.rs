//! Hot-leaf physical planning: one `DataSourceExec` over a set of Parquet or
//! Vortex files, their per-file statistics, time-bound proofs, and prepared
//! Top-K sort evidence.
//!
//! Oracle selects the files and owns where they come from; this module only
//! turns a selected set into the physical leaf every fused operator reads.

use std::any::Any;
use std::sync::Arc;

use arrow::datatypes::{Schema, SchemaRef};
use datafusion::common::Statistics;
use datafusion::common::stats::Precision;
use datafusion::config::ConfigOptions;
use datafusion::datasource::listing::PartitionedFile;
use datafusion::datasource::physical_plan::{FileGroup, FileScanConfigBuilder, FileSource};
use datafusion::datasource::source::{DataSource, DataSourceExec};
use datafusion::error::{DataFusionError, Result as DataFusionResult};
use datafusion::execution::object_store::ObjectStoreUrl;
use datafusion::physical_plan::ExecutionPlan;
use datafusion_datasource::compute_all_files_statistics;
use wyrd_spec::DataTenantId;

use crate::catalog::TimePrecision;
use crate::catalog::iceberg_storage::BifrostIcebergStorage;

/// Where a hot leaf's Parquet objects live.
pub enum HotObjects {
    /// Immutable objects under the warehouse, read through the node's storage
    /// owner and footer cache.
    Warehouse(Arc<BifrostIcebergStorage>),
    /// Scribe staged runs on this node's disk. They are rewritable, so their
    /// footers are never cached; the lease, when present, keeps them on disk
    /// for as long as the plan holds its files, and `decode_depot` shares the
    /// pod's pool-governed cross-query decode buffer depot.
    Staged {
        /// Optional lease keeping staged run files pinned on disk.
        lease: Option<Arc<dyn Any + Send + Sync>>,
        /// Shared, pool-governed cross-query decode buffer depot.
        decode_depot: Option<crate::resources::DecodeBufferDepot>,
    },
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
pub fn hot_file_scan(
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
        HotFileScanHints {
            max_partitions,
            ..HotFileScanHints::default()
        },
    )
}

/// Resolves a cached prepared top-K file index for a tenant-proved warehouse
/// file path from either the metadata cache or the immutable file cache.
fn lookup_prepared_index(
    objects: &HotObjects,
    path: &str,
    size: u64,
    tenant: Option<DataTenantId>,
) -> Option<crate::fused::top_k_scan::SharedPreparedFileIndex> {
    let (HotObjects::Warehouse(store), Some(tenant)) = (objects, tenant) else {
        return None;
    };
    store
        .storage()
        .metadata_cache()
        .and_then(|cache| crate::vortex_scan::try_get_cached_vortex_file(cache, path, tenant, size))
        .and_then(|cached| {
            cached.prepared_index().map(|entry| {
                crate::fused::top_k_scan::SharedPreparedFileIndex::from_charged(Arc::clone(entry))
            })
        })
        .or_else(|| {
            store
                .storage()
                .immutable_file_cache()
                .and_then(|fc| {
                    fc.get_prepared_index(&crate::storage::file_cache::PreparedIndexKey {
                        tenant_id: tenant,
                        object: crate::storage::dictionary::cache::warehouse_object_identity(path),
                    })
                })
                .map(crate::fused::top_k_scan::SharedPreparedFileIndex::from_charged)
        })
}

/// Marker extension attached alongside a [`vortex_datafusion::VortexAccessPlan`]
/// whose row ranges were derived strictly by conservative split-level predicate
/// pruning (`ScanSizer`).
///
/// Proves that every excluded row in the file fails the scan's pushed `WHERE`
/// predicate, so whole-file predicate-evaluating operators (such as
/// `VortexTopKScanExec`'s `whole_dict_heads` fast path) remain sound over the
/// whole file without ever mistaking an external row-range filter for a
/// predicate superset.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PredicateSupersetRowRanges;

/// Converts one [`HotFileSource`] into a `DataFusion` [`PartitionedFile`] with
/// relativized path, per-file statistics, optional staged lease, and sort
/// evidence when available.
///
/// `footer`, when present, is this file's tenant-proved cached Vortex footer;
/// its exact zero null counts become per-file `null_count` proofs through
/// [`with_zero_null_proofs`].
///
/// # Errors
///
/// Returns the `DataFusion` error raised when a warehouse location is outside
/// the configured warehouse root.
fn build_partitioned_file(
    file: HotFileSource,
    objects: &HotObjects,
    schema: &SchemaRef,
    time_column: Option<&str>,
    hints: &HotFileScanHints<'_>,
    idx: usize,
) -> DataFusionResult<PartitionedFile> {
    let footer = hints.footers.get(idx).and_then(Option::as_deref);
    let row_ranges = hints.row_ranges.get(idx).and_then(Option::as_deref);
    let footer_pair =
        footer.map(|footer| (footer.file().footer(), footer.storage_schema().as_ref()));
    let statistics = with_footer_column_bounds(
        with_zero_null_proofs(file.statistics(schema, time_column), schema, footer_pair),
        schema,
        footer_pair,
    );
    let size = u64::try_from(file.size_bytes).unwrap_or(u64::MAX);
    let path = match objects {
        HotObjects::Warehouse(store) => store
            .relativize(&file.location)
            .map_err(|error| DataFusionError::External(Box::new(error)))?,
        HotObjects::Staged { .. } => file.location.clone(),
    };
    let prepared_index = lookup_prepared_index(objects, &path, size, hints.tenant);
    let sort_evidence = hints
        .cached_snapshot
        .and_then(|snap| snap.sort_order_for_file(&file.location))
        .map(|order| {
            crate::fused::top_k_scan::PartSortEvidence::from_iceberg_sort_order(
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
    if let Some(ranges) = row_ranges
        && !ranges.is_empty()
    {
        partitioned = partitioned
            .with_extension(
                vortex_datafusion::VortexAccessPlan::default().with_row_ranges(ranges.to_vec()),
            )
            .with_extension(PredicateSupersetRowRanges);
    }
    Ok(partitioned)
}

/// Adds `Precision::Exact(0)` `null_count` to `statistics` for every `schema`
/// column whose tenant-proved Vortex `footer` and sealed storage schema
/// exactly record zero nulls (every column of an empty file).
///
/// Sound under any pushed filter: a filter only removes rows, so a column
/// the whole file proves null-free stays null-free in every filtered subset.
/// Only zero is recorded; a positive file null count is not a count of the
/// scan's output, so it stays `Absent`, as do row counts and bounds. Reads
/// only each column's footer null count and converts no min/max bound.
/// `None` statistics gain an unknown base only when a column is proved.
pub fn with_zero_null_proofs(
    mut statistics: Option<Statistics>,
    schema: &Schema,
    footer: Option<(&vortex::file::Footer, &Schema)>,
) -> Option<Statistics> {
    let Some((footer, storage_schema)) = footer else {
        return statistics;
    };
    let empty = footer.row_count() == 0;
    for (idx, field) in schema.fields().iter().enumerate() {
        if empty
            || crate::vortex::evidence::exact_null_count(footer, storage_schema, field) == Some(0)
        {
            let base = statistics.get_or_insert_with(|| Statistics::new_unknown(schema));
            if let Some(column) = base.column_statistics.get_mut(idx) {
                column.null_count = Precision::Exact(0);
            }
        }
    }
    statistics
}

/// Fills absent per-column `min_value`/`max_value` bounds on `statistics` from
/// a tenant-proved Vortex `footer` so `DataFusion`'s `FilePruner` can skip
/// disjoint files under static or join-pushed dynamic predicates before opening
/// them.
///
/// Only `min_value` and `max_value` are populated, leaving `num_rows` and
/// `null_count` untouched; merged scan statistics stay inexact under
/// [`hot_file_scan_with_statistics`] unless the caller explicitly proved exact
/// table-level statistics.
fn with_footer_column_bounds(
    mut statistics: Option<Statistics>,
    schema: &Schema,
    footer: Option<(&vortex::file::Footer, &Schema)>,
) -> Option<Statistics> {
    let Some((footer, storage_schema)) = footer else {
        return statistics;
    };
    if footer.row_count() == 0 {
        return statistics;
    }
    for (idx, field) in schema.fields().iter().enumerate() {
        let already_bounded = statistics
            .as_ref()
            .and_then(|stats| stats.column_statistics.get(idx))
            .is_some_and(|col| {
                !matches!(col.min_value, Precision::Absent)
                    && !matches!(col.max_value, Precision::Absent)
            });
        if already_bounded {
            continue;
        }
        let (min, max) =
            crate::vortex::evidence::exact_column_bounds(footer, storage_schema, field);
        if min.is_none() && max.is_none() {
            continue;
        }
        let base = statistics.get_or_insert_with(|| Statistics::new_unknown(schema));
        if let Some(column) = base.column_statistics.get_mut(idx) {
            if matches!(column.min_value, Precision::Absent)
                && let Some(min) = min
            {
                column.min_value = Precision::Exact(min);
            }
            if matches!(column.max_value, Precision::Absent)
                && let Some(max) = max
            {
                column.max_value = Precision::Exact(max);
            }
        }
    }
    statistics
}

/// Each scanned file's tenant-proved cached Vortex footer in scan file order,
/// `None` for a file whose footer was not opened and validated.
pub type FileFooters = [Option<Arc<crate::storage::dictionary::cache::CachedOpenedVortexFile>>];

/// Each scanned file's conservative surviving physical row ranges derived from
/// split-level pruning in scan file order, `None` when the full file survives.
pub type FileRowRanges = [Option<Vec<std::ops::Range<u64>>>];

/// Optional statistics, snapshot, tenant, footer, and pruning hints supplied to
/// [`hot_file_scan_with_statistics`].
#[derive(Default)]
pub struct HotFileScanHints<'a> {
    /// Upper bound on scan partitions after split-level sizing.
    pub max_partitions: Option<usize>,
    /// Verified exact merged statistics for unfiltered, delete-free scans.
    pub exact_statistics: Option<Statistics>,
    /// Cached pinned Iceberg snapshot providing per-file sort evidence.
    pub cached_snapshot: Option<&'a crate::catalog::CachedPinnedSnapshot>,
    /// Authenticated tenant scoping prepared-index lookups.
    pub tenant: Option<DataTenantId>,
    /// Per-file tenant-proved cached footers aligned with `files`.
    pub footers: &'a FileFooters,
    /// Per-file conservative surviving row ranges aligned with `files`.
    pub row_ranges: &'a FileRowRanges,
}

/// Like [`hot_file_scan`], optionally supplying verified `exact_statistics`
/// derived from already tenant-proved cached Vortex footers for an unfiltered,
/// delete-free, published-only scan, `footers`, each file's tenant-proved
/// cached footer in `files` order (empty when none are known), and
/// `row_ranges`, each file's conservative surviving row ranges from split-level
/// pruning (empty when none were pre-pruned).
///
/// Whenever `exact_statistics` is `None` (staged runs, hot files, live routes,
/// filtered scans, or any unvalidated footer), all merged statistics remain
/// `Precision::Inexact`. A file with a footer still carries its own exact zero
/// null counts (see [`with_zero_null_proofs`]) on filtered scans, which is what
/// lets fused kernels prove a nullable key null-free under a `WHERE` clause.
///
/// # Errors
///
/// Returns the `DataFusion` error raised when a warehouse location is outside
/// the warehouse or the file statistics cannot be merged.
pub fn hot_file_scan_with_statistics(
    source: Arc<dyn FileSource>,
    files: Vec<HotFileSource>,
    objects: &HotObjects,
    schema: &SchemaRef,
    time_column: Option<&str>,
    options: &Arc<ConfigOptions>,
    hints: HotFileScanHints<'_>,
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
        .enumerate()
        .map(|(idx, file)| build_partitioned_file(file, objects, schema, time_column, &hints, idx))
        .collect::<DataFusionResult<Vec<_>>>()?;
    let partitions = hints
        .max_partitions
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
    let statistics = hints.exact_statistics.unwrap_or(inexact_statistics);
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

/// One validated immutable hot-file source selected by the pinned cut.
#[derive(Debug, Clone)]
pub struct HotFileSource {
    /// Absolute warehouse location of a hot object, or the local filesystem
    /// path of a Scribe staged run.
    pub location: String,
    /// The object's exact size, from the manifest or the staged run's file.
    pub size_bytes: usize,
    /// Exact row count the manifest records, or `None` for a staged run
    /// whose count is not known before its footer is read.
    ///
    /// Reported as inexact statistics, so `DataFusion` decides whether to
    /// split a hot scan as it does for a listing table, and `count(*)` still
    /// opens the file and proves its footer.
    pub row_count: Option<u64>,
    /// Immutable time-column interval this object declares, or the exact
    /// reason it declares none.
    ///
    /// Carried from the durable `vala.file_list` row so a scan can decide the
    /// file before it is opened. Unusable statistics retain the file.
    pub event_time: crate::catalog::event_time::EventTimeStatistics,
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
    pub fn statistics(&self, schema: &Schema, time_column: Option<&str>) -> Option<Statistics> {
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
pub fn set_time_bounds_checked(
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
    if !schema.field(index).is_nullable() && min != max {
        column.null_count = Precision::Exact(0);
    }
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
pub fn set_time_bounds(
    statistics: &mut Statistics,
    schema: &Schema,
    time_column: &str,
    min_micros: i64,
    max_micros: i64,
) {
    let _ = set_time_bounds_checked(statistics, schema, time_column, min_micros, max_micros);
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
    pub(crate) fn record(projection: Option<&[String]>) {
        if let Ok(mut observed) = OBSERVED.lock() {
            observed.push(projection.map(<[String]>::to_vec));
        }
    }
}
