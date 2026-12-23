//! Hot Parquet and Vortex file scan builders, snapshot file publishing,
//! time-bound pruning, and cached snapshot pruning statistics.

use super::*;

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
    time_column: &str,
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
    let time_field = scan
        .table()
        .metadata()
        .current_schema()
        .field_by_name(time_column)
        .map(|field| field.id);
    Ok(tasks
        .into_iter()
        .map(|task| {
            let event_time = match (time_field, &task.partition_spec, &task.partition) {
                (Some(field_id), Some(spec), Some(partition)) => {
                    crate::catalog::event_time::EventTimeStatistics::from_partition(
                        spec, partition, field_id,
                    )
                }
                _ => crate::catalog::event_time::EventTimeStatistics::Unusable(
                    crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                ),
            };
            HotFileSource {
                location: task.data_file_path,
                size_bytes: usize::try_from(task.file_size_in_bytes).unwrap_or(usize::MAX),
                row_count: task.record_count,
                event_time,
            }
        })
        .collect())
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
