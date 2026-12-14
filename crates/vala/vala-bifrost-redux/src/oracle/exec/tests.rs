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
pub(in crate::oracle) fn warehouse_objects(root: &std::path::Path) -> Arc<BifrostIcebergStorage> {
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
pub(in crate::oracle) fn fixture_writer_properties(bloom_columns: &[String]) -> WriterProperties {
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
    let decoded =
        parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(published.clone())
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
    let wide_rows = parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder::try_new(wide)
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
    let published = write_grouped_fixture(&schema, &[service_block(&schema, "checkout", 0, ROWS)]);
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
                        FixedSizeBinaryArray::try_from_iter(ids.iter()).expect("16-byte trace ids"),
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
        hot_file_plan(&published, &trace_id_schema(), Some(filter)).select_row_groups(vec![0, 1])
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
        physical_plan_from_bytes_with_extension_codec, physical_plan_to_bytes_with_extension_codec,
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

    let foreign = TenantWarehouseReads::new(Arc::clone(table.warehouse()), DataTenantId::new_v7())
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
        assert_bloom_pruning_for_schema(root.path(), &table, &file, label).await;
        assert_null_pruning_for_schema(root.path(), &table, &file, label).await;
    }
}

/// Verifies Bloom-filter pruning on absent and present `IN` lists for a
/// single file-schema metadata variant.
///
/// # Panics
///
/// Panics when the fixture cannot be written or read, fewer than 32
/// Bloom-negative probes exist, or pruning counts or returned ids differ.
async fn assert_bloom_pruning_for_schema(
    root: &std::path::Path,
    table: &SchemaRef,
    file: &SchemaRef,
    label: &str,
) {
    // One row group of `svc-000`, `svc-010`, ... `svc-400`, with
    // `svc-040` written twice.
    let services = (0..=40)
        .map(|step| Some(format!("svc-{:03}", step * 10)))
        .chain([Some("svc-040".to_owned())])
        .collect::<Vec<_>>();
    let bloom_name = format!("bloom-{label}.parquet");
    let bloom = write_service_groups(root, &bloom_name, file, &[&services]);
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
            root,
            &bloom_name,
            bloom.0,
            table,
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
        root,
        &bloom_name,
        bloom.0,
        table,
        &col("service_name").in_list(present, false),
    )
    .await;
    assert_eq!(ids, vec![4, 10, 41], "{label}: present four-value list");
}

/// Verifies `IN`/`NOT IN` with `NULL`, `IS NULL`, and `IS NOT NULL`
/// null-count pruning for a single file-schema metadata variant.
///
/// # Panics
///
/// Panics when the fixture cannot be written or read, or when returned ids
/// or null-count pruning metrics differ.
async fn assert_null_pruning_for_schema(
    root: &std::path::Path,
    table: &SchemaRef,
    file: &SchemaRef,
    label: &str,
) {
    // Groups of mixed, all-null, and null-free values.
    let nulls_name = format!("nulls-{label}.parquet");
    let nulls = write_service_groups(
        root,
        &nulls_name,
        file,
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
        let (ids, pruning) = scan_service_ids(root, &nulls_name, nulls.0, table, &predicate).await;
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
    let files = write_event_time_fixture_files(root.path(), &schema, lower, upper);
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
    assert_event_time_scan_pruning(&plan, &batches, lower, upper);
}

/// Writes overlapping, endpoint, unusable, and missing-disjoint hot-file
/// fixtures for event-time pruning tests.
///
/// # Panics
///
/// Panics when any fixture file cannot be written.
fn write_event_time_fixture_files(
    root: &std::path::Path,
    schema: &SchemaRef,
    lower: i64,
    upper: i64,
) -> Vec<HotFileSource> {
    let bounded =
        |min_micros, max_micros| crate::catalog::event_time::EventTimeStatistics::Bounded {
            min_micros,
            max_micros,
        };
    let written = |name: &str, values: &[i64], event_time| HotFileSource {
        event_time,
        ..split_file(name, write_split_fixture(&root.join(name), schema, values))
    };
    vec![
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
    ]
}

/// Asserts that the event-time scan returned the exact overlapping rows,
/// pruned only the one disjoint file, and kept merged bounds inexact.
///
/// # Panics
///
/// Panics when values, pruned file count, or statistics exactness differ.
fn assert_event_time_scan_pruning(
    plan: &Arc<dyn ExecutionPlan>,
    batches: &[RecordBatch],
    lower: i64,
    upper: i64,
) {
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
        Some(_) => plan,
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
async fn collect_int64(mut stream: datafusion::execution::SendableRecordBatchStream) -> Vec<i64> {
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

include!("tests/projection_and_routing.rs");

include!("tests/vortex_stats_and_cache.rs");
