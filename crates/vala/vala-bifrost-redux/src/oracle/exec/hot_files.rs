//! Hot Parquet and Vortex file scan builders, snapshot file publishing,
//! time-bound pruning, and cached snapshot pruning statistics.

use super::*;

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
pub(in crate::oracle) fn hot_parquet_scan(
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
pub(in crate::oracle) fn hot_file_scan(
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
        (max_partitions, None, None, None, &[]),
    )
}

/// Resolves a cached prepared top-K file index for a tenant-proved warehouse
/// file path from either the metadata cache or the immutable file cache.
fn lookup_prepared_index(
    objects: &HotObjects,
    path: &str,
    size: u64,
    tenant: Option<DataTenantId>,
) -> Option<super::super::fused::top_k_scan::SharedPreparedFileIndex> {
    let (HotObjects::Warehouse(store), Some(tenant)) = (objects, tenant) else {
        return None;
    };
    store
        .storage()
        .metadata_cache()
        .and_then(|cache| {
            super::super::vortex_scan::try_get_cached_vortex_file(cache, path, tenant, size)
        })
        .and_then(|cached| {
            cached.prepared_index().map(|entry| {
                super::super::fused::top_k_scan::SharedPreparedFileIndex::from_charged(Arc::clone(
                    entry,
                ))
            })
        })
        .or_else(|| {
            store
                .storage()
                .immutable_file_cache()
                .and_then(|fc| {
                    fc.get_prepared_index(&crate::storage::file_cache::PreparedIndexKey {
                        tenant_id: tenant,
                        object: crate::storage::file_cache::ObjectIdentity::from_path(path, None),
                    })
                })
                .map(super::super::fused::top_k_scan::SharedPreparedFileIndex::from_charged)
        })
}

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
    cached_snapshot: Option<&crate::catalog::CachedPinnedSnapshot>,
    tenant: Option<DataTenantId>,
    footer: Option<&crate::storage::dictionary::cache::CachedOpenedVortexFile>,
) -> DataFusionResult<PartitionedFile> {
    let statistics = with_zero_null_proofs(
        file.statistics(schema, time_column),
        schema,
        footer.map(|footer| (footer.file().footer(), footer.storage_schema().as_ref())),
    );
    let size = u64::try_from(file.size_bytes).unwrap_or(u64::MAX);
    let path = match objects {
        HotObjects::Warehouse(store) => store
            .relativize(&file.location)
            .map_err(|error| DataFusionError::External(Box::new(error)))?,
        HotObjects::Staged { .. } => file.location.clone(),
    };
    let prepared_index = lookup_prepared_index(objects, &path, size, tenant);
    let sort_evidence = cached_snapshot
        .and_then(|snap| snap.sort_order_for_file(&file.location))
        .map(|order| {
            super::super::fused::top_k_scan::PartSortEvidence::from_iceberg_sort_order(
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
pub(super) fn with_zero_null_proofs(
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

/// Each scanned file's tenant-proved cached Vortex footer in scan file order,
/// `None` for a file whose footer was not opened and validated.
pub(super) type FileFooters =
    [Option<Arc<crate::storage::dictionary::cache::CachedOpenedVortexFile>>];

/// Like [`hot_file_scan`], optionally supplying verified `exact_statistics`
/// derived from already tenant-proved cached Vortex footers for an unfiltered,
/// delete-free, published-only scan, and `footers`, each file's tenant-proved
/// cached footer in `files` order (empty when none are known).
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
pub(super) fn hot_file_scan_with_statistics(
    source: Arc<dyn FileSource>,
    files: Vec<HotFileSource>,
    objects: &HotObjects,
    schema: &SchemaRef,
    time_column: Option<&str>,
    options: &Arc<ConfigOptions>,
    (max_partitions, exact_statistics, cached_snapshot, tenant, footers): (
        Option<usize>,
        Option<Statistics>,
        Option<&crate::catalog::CachedPinnedSnapshot>,
        Option<DataTenantId>,
        &FileFooters,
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
        .enumerate()
        .map(|(idx, file)| {
            let footer = footers.get(idx).and_then(Option::as_deref);
            build_partitioned_file(
                file,
                objects,
                schema,
                time_column,
                cached_snapshot,
                tenant,
                footer,
            )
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
pub(in crate::oracle) async fn published_files(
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
    pub(super) fn statistics(
        &self,
        schema: &Schema,
        time_column: Option<&str>,
    ) -> Option<Statistics> {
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
pub(super) fn set_time_bounds_checked(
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
pub(super) fn cached_published_files(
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
pub(super) struct CachedSnapshotPruningStatistics<'a> {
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
pub(super) fn iceberg_datum_to_scalar(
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
