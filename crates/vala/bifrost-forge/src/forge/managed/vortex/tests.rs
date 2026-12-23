//! Bifrost/Vortex-specific integration tests for the thin Forge Vortex
//! compaction adapter.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use arrow::array::{
    Array as _, ArrayRef, BinaryArray, FixedSizeBinaryArray, Int64Array, RecordBatch, StringArray,
    TimestampMicrosecondArray,
};
use arrow::compute::cast;
use arrow::datatypes::{DataType, Field, Schema};
use futures_util::StreamExt as _;
use iceberg::TableIdent;
use iceberg::io::{FileIOBuilder, FileRead, LocalFsStorageFactory};
use iceberg::metadata_columns::{
    RESERVED_COL_NAME_LAST_UPDATED_SEQUENCE_NUMBER, RESERVED_COL_NAME_ROW_ID,
};
use iceberg::scan::FileScanTask;
use iceberg::spec::{
    DataFile, DataFileFormat, FormatVersion, Literal, NestedField, NullOrder, PrimitiveLiteral,
    PrimitiveType, Schema as IcebergSchema, SortDirection, SortField, SortOrder, Struct,
    TableMetadataBuilder, Transform, Type, UnboundPartitionSpec, VariantType,
};
use iceberg::table::Table;
use iceberg_compaction_core::compaction::CompactionPlan;
use iceberg_compaction_core::file_selection::FileGroup;
use iceberg_compaction_core::managed::rewrite::{
    MAX_OPEN_PARTITION_WRITERS, RewriteExecutionMetrics,
};
use iceberg_compaction_core::managed::{
    AttemptId, ManagedExecutionContext, OutputIdentity, RewriteEvent, RewriteObserver, SpillLease,
};
use parquet::variant::{VariantArray, json_to_variant, unshred_variant, variant_to_json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vortex::file::OpenOptionsSessionExt;
use vortex::io::VortexReadAt;
use vortex::layout::scan::scan_builder::ScanBuilder;
use wyrd_spec::DataTenantId;
use wyrd_spec::vala::ids::TableVersion;

use super::reader::{FileIoReadAt, vortex_array_to_batch};
use super::{VortexRewriteParams, rewrite_vortex_plan, rewrite_vortex_plan_inner};
use crate::forge::error::ForgeError;
use crate::forge::managed::identity::ForgeOutputIdentity;
use crate::forge::managed::observer::ForgeRewriteObserver;
use crate::forge::managed::policy::ForgeTablePolicy;
use bifrost_storage::resources::vortex_runtime::laned_vortex_runtime;
use bifrost_storage::resources::{BifrostRole, BifrostRuntimeResources};
use bifrost_storage::tables::fields::PARQUET_FIELD_ID;
use bifrost_storage::vortex::{
    BifrostVortexWriter, VortexSeal, VortexWriterOptions, bifrost_session, storage_schema,
};

/// Builds a local filesystem [`iceberg::io::FileIO`] rooted at the host filesystem.
fn local_file_io() -> iceberg::io::FileIO {
    FileIOBuilder::new(Arc::new(LocalFsStorageFactory)).build()
}

/// Generates one valid test tenant identifier.
fn test_tenant() -> DataTenantId {
    DataTenantId::new(Uuid::now_v7()).expect("test tenant")
}

/// Writes one sealed `.vortex` file to `path` as streaming ingest does and
/// returns its byte length.
fn write_vortex_fixture(
    path: &Path,
    batch: &RecordBatch,
    tenant: DataTenantId,
    object_identity: &str,
) -> u64 {
    write_vortex_fixture_with(
        path,
        batch,
        tenant,
        object_identity,
        VortexWriterOptions::default(),
    )
}

/// Writes one sealed `.vortex` file to `path` with `options` and returns its
/// byte length.
fn write_vortex_fixture_with(
    path: &Path,
    batch: &RecordBatch,
    tenant: DataTenantId,
    object_identity: &str,
    options: VortexWriterOptions<'_>,
) -> u64 {
    let file = std::fs::File::create(path).expect("create fixture file");
    let mut writer =
        BifrostVortexWriter::try_new_with_options(file, &batch.schema(), object_identity, options)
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
    bifrost_storage::resources::ForgeResources,
) {
    let roles = BifrostRuntimeResources::composed_for_test(
        64 * 1024 * 1024,
        scratch_budget_bytes,
        [BifrostRole::Forge],
    );
    let forge = roles.forge().expect("Forge capability");
    let (factory, _) = bifrost_storage::resources::spill::charged_spill_factory(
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
        data_location: bifrost_storage::catalog::layout::forge_data_location(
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

/// Builds the required `ts` timestamp field every fixture schema leads with.
fn ts_field() -> Arc<NestedField> {
    Arc::new(NestedField::required(
        1,
        "ts",
        Type::Primitive(PrimitiveType::Timestamp),
    ))
}

/// Builds a schema holding only the required `ts` timestamp column.
fn ts_schema() -> IcebergSchema {
    IcebergSchema::builder()
        .with_schema_id(0)
        .with_fields(vec![ts_field()])
        .build()
        .expect("schema")
}

/// Builds a schema with `ts` and one required string column `column` (field id 2).
fn ts_string_schema(column: &str) -> IcebergSchema {
    IcebergSchema::builder()
        .with_schema_id(0)
        .with_fields(vec![
            ts_field(),
            Arc::new(NestedField::required(
                2,
                column,
                Type::Primitive(PrimitiveType::String),
            )),
        ])
        .build()
        .expect("schema")
}

/// Builds a schema with `ts` and required `f0`..`f3` columns of `primitive`.
fn ts_float_schema(schema_id: i32, primitive: &PrimitiveType) -> IcebergSchema {
    let mut fields = vec![ts_field()];
    for (id, name) in (2..).zip(["f0", "f1", "f2", "f3"]) {
        fields.push(Arc::new(NestedField::required(
            id,
            name,
            Type::Primitive(primitive.clone()),
        )));
    }
    IcebergSchema::builder()
        .with_schema_id(schema_id)
        .with_fields(fields)
        .build()
        .expect("float schema")
}

/// Builds an ascending, nulls-first identity sort order on field `source_id`.
fn ascending_sort(schema: &IcebergSchema, source_id: i32) -> SortOrder {
    SortOrder::builder()
        .with_order_id(1)
        .with_sort_field(SortField {
            source_id,
            transform: Transform::Identity,
            direction: SortDirection::Ascending,
            null_order: NullOrder::First,
        })
        .build(schema)
        .expect("sort order")
}

/// Builds a read-only local Iceberg table `ns.<name>` located at `root`.
fn local_table(
    schema: IcebergSchema,
    spec: UnboundPartitionSpec,
    sort_order: SortOrder,
    root: &Path,
    version: FormatVersion,
    name: &str,
) -> Table {
    let metadata = TableMetadataBuilder::new(
        schema,
        spec,
        sort_order,
        root.to_string_lossy().into_owned(),
        version,
        HashMap::new(),
    )
    .expect("builder")
    .build()
    .expect("metadata")
    .metadata;
    Table::builder()
        .file_io(local_file_io())
        .metadata(metadata)
        .identifier(TableIdent::from_strs(["ns", name]).expect("ident"))
        .readonly(true)
        .runtime(iceberg::Runtime::current())
        .disable_cache()
        .build()
        .expect("table")
}

/// Builds a one-file, unpartitioned compaction plan over a local Vortex fixture.
fn single_file_plan(uri: String, len: u64, schema: IcebergSchema) -> CompactionPlan {
    CompactionPlan::new(
        FileGroup::new(vec![vortex_scan_task(
            uri,
            len,
            Arc::new(schema),
            None,
            None,
            None,
            None,
        )]),
        "main",
        1,
    )
}

/// Builds rewrite parameters on the `ts` time axis with no Bloom columns.
fn rewrite_params<'a>(
    plan: &'a CompactionPlan,
    table: &'a Table,
    policy: &'a ForgeTablePolicy,
    tenant: DataTenantId,
    attempt_id: Uuid,
    context: &'a ManagedExecutionContext,
) -> VortexRewriteParams<'a> {
    VortexRewriteParams {
        plan,
        table,
        policy,
        tenant,
        attempt_id,
        context,
        time_column: "ts",
        bloom_columns: &[],
    }
}

/// Builds a managed context that reports to a fresh [`ForgeRewriteObserver`].
fn observed_context(
    attempt_id: Uuid,
    spill_root: &Path,
    scratch_budget_bytes: u64,
) -> (
    Arc<ForgeRewriteObserver>,
    Arc<ManagedExecutionContext>,
    bifrost_storage::resources::ForgeResources,
) {
    let observer = Arc::new(ForgeRewriteObserver::new());
    let (context, forge) = test_managed_context(
        attempt_id,
        &CancellationToken::new(),
        Arc::clone(&observer) as Arc<dyn RewriteObserver>,
        spill_root,
        scratch_budget_bytes,
    );
    (observer, context, forge)
}

/// Advances the xorshift `state` and renders `words` 16-hex-digit words as one payload.
fn xorshift_payload(state: &mut u64, words: usize) -> String {
    let mut payload = String::with_capacity(words * 16);
    for _ in 0..words {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        let _ = std::fmt::Write::write_fmt(&mut payload, format_args!("{:016x}", *state));
    }
    payload
}

/// Writes `file_count` `ts`/`payload` fixtures whose `ts` descends within each
/// file and interleaves across files, returning their scan tasks and per-file
/// `ts` values. `lineage` supplies each file's `(first_row_id, data_sequence_number)`.
fn write_descending_payload_fixtures(
    dir: &Path,
    tenant: DataTenantId,
    schema: &IcebergSchema,
    (file_count, rows_per_file): (usize, usize),
    mut state: u64,
    lineage: impl Fn(usize) -> (Option<i64>, Option<i64>),
) -> (Vec<FileScanTask>, Vec<Vec<i64>>) {
    let arrow_schema = Arc::new(iceberg::arrow::schema_to_arrow_schema(schema).expect("arrow"));
    let mut tasks = Vec::with_capacity(file_count);
    let mut file_ts = Vec::with_capacity(file_count);
    for file_idx in 0..file_count {
        let ts_vals: Vec<i64> = (0..rows_per_file)
            .map(|row_idx| {
                1_700_000_000_000_000
                    + i64::try_from((rows_per_file - row_idx) * file_count + file_idx)
                        .expect("fits i64")
            })
            .collect();
        let payloads: Vec<String> = (0..rows_per_file)
            .map(|_| xorshift_payload(&mut state, 8))
            .collect();
        let payload_refs: Vec<&str> = payloads.iter().map(String::as_str).collect();
        let batch = RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![
                Arc::new(TimestampMicrosecondArray::from(ts_vals.clone())),
                Arc::new(StringArray::from(payload_refs)),
            ],
        )
        .expect("batch");
        let path = dir.join(format!("in_{file_idx:02}.vortex"));
        let uri = path.to_string_lossy().into_owned();
        let compacted = VortexWriterOptions {
            two_layer_compact: true,
            ..Default::default()
        };
        let len = write_vortex_fixture_with(&path, &batch, tenant, &uri, compacted);
        let (first_row_id, data_seq) = lineage(file_idx);
        tasks.push(vortex_scan_task(
            uri,
            len,
            Arc::new(schema.clone()),
            None,
            None,
            first_row_id,
            data_seq,
        ));
        file_ts.push(ts_vals);
    }
    (tasks, file_ts)
}

/// Writes `file_count` `Float`-column fixtures over `schema` whose `f0` is noise
/// and whose `f1`..`f3` are long runs, so a `Double` target expands on rewrite.
fn write_expanding_float_fixtures(
    dir: &Path,
    tenant: DataTenantId,
    schema: &IcebergSchema,
    file_count: usize,
    rows_per_file: usize,
) -> Vec<FileScanTask> {
    let arrow_schema = Arc::new(iceberg::arrow::schema_to_arrow_schema(schema).expect("arrow"));
    let mut rng_f = 0xDEAD_BEEF_1357_2468_u64;
    let mut next_f32 = || -> f32 {
        rng_f ^= rng_f << 13;
        rng_f ^= rng_f >> 7;
        rng_f ^= rng_f << 17;
        let bits = u32::try_from(rng_f & 0xFFFF_FFFF).expect("masked u32");
        f32::from_bits((bits & 0x007F_FFFF) | 0x3F80_0000)
    };
    let mut tasks = Vec::with_capacity(file_count);
    for file_idx in 0..file_count {
        let mut ts_vals = Vec::with_capacity(rows_per_file);
        let (mut f0, mut f1, mut f2, mut f3) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for row_idx in 0..rows_per_file {
            let seq = i64::try_from(file_idx * rows_per_file + row_idx).expect("fits i64");
            ts_vals.push(1_700_000_000_000_000 + seq);
            f0.push(next_f32());
            let run_val =
                f32::from(u16::try_from(file_idx * 512 + row_idx / 64).expect("run_val fits u16"));
            f1.push(run_val);
            f2.push(run_val * 1.5 + 0.125);
            f3.push(run_val * 2.25 + 0.375);
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![
                Arc::new(TimestampMicrosecondArray::from(ts_vals)),
                Arc::new(arrow::array::Float32Array::from(f0)),
                Arc::new(arrow::array::Float32Array::from(f1)),
                Arc::new(arrow::array::Float32Array::from(f2)),
                Arc::new(arrow::array::Float32Array::from(f3)),
            ],
        )
        .expect("expand batch");
        let path = dir.join(format!("soft_expand_{file_idx:02}.vortex"));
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
    tasks
}

/// Reads every `(ts, _row_id, _last_updated_sequence_number)` tuple from one
/// output, asserting the file is sorted by `ts`.
///
/// # Panics
/// Panics when a lineage column is missing or mistyped, or when `ts` is not
/// non-decreasing across the file.
async fn read_sorted_lineage(path: &str, tenant: DataTenantId) -> Vec<(i64, i64, i64)> {
    let mut observed = Vec::new();
    let mut prev_ts = i64::MIN;
    for b in read_vortex_batches(path, tenant).await {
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
    observed
}

/// Writes four unsorted `Long`-`ts` fixtures whose payloads are null every fifth
/// row, returning their `file://` scan tasks and every expected `(ts, payload)`.
fn write_unsorted_nullable_fixtures(
    dir: &Path,
    tenant: DataTenantId,
    schema: &Arc<IcebergSchema>,
) -> (Vec<FileScanTask>, Vec<(i64, Option<String>)>) {
    let arrow_schema =
        Arc::new(iceberg::arrow::schema_to_arrow_schema(schema).expect("arrow schema"));
    let mut expected_rows = Vec::new();
    let mut tasks = Vec::new();
    for file_idx in 0..4_i64 {
        let mut ts_vals = Vec::with_capacity(64);
        let mut payloads = Vec::with_capacity(64);
        for row in 0..64_i64 {
            let ts = (3 - file_idx) * 100 + (63 - row);
            let payload = (row % 5 != 0).then(|| format!("file-{file_idx}-row-{row}"));
            expected_rows.push((ts, payload.clone()));
            ts_vals.push(ts);
            payloads.push(payload);
        }
        let batch = RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![
                Arc::new(Int64Array::from(ts_vals)),
                Arc::new(StringArray::from(payloads)),
            ],
        )
        .expect("input batch");
        let path = dir.join(format!("unsorted_{file_idx}.vortex"));
        let uri = format!("file://{}", path.display());
        let len = write_vortex_fixture(&path, &batch, tenant, &uri);
        tasks.push(vortex_scan_task(
            uri,
            len,
            Arc::clone(schema),
            None,
            None,
            None,
            Some(file_idx + 1),
        ));
    }
    (tasks, expected_rows)
}

/// Reads every `(ts, payload)` row from `file://` outputs through [`bifrost_storage::vortex::SealedRun`].
fn read_sealed_rows(outputs: &[DataFile], tenant: DataTenantId) -> Vec<(i64, Option<String>)> {
    let mut rows = Vec::new();
    for output in outputs {
        let local_path = output
            .file_path()
            .strip_prefix("file://")
            .expect("file:// output path");
        let run = bifrost_storage::vortex::SealedRun::open(Path::new(local_path), tenant)
            .expect("open compacted output");
        for batch in run.into_batches(None, 128).expect("plan read") {
            let batch = batch.expect("decode batch");
            let ts_col = batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("ts col");
            let payload_col = batch
                .column(1)
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("payload col");
            for row in 0..batch.num_rows() {
                let payload =
                    (!payload_col.is_null(row)).then(|| payload_col.value(row).to_owned());
                rows.push((ts_col.value(row), payload));
            }
        }
    }
    rows
}

/// Asserts `spill_root` holds no leftover temp files after `failure`.
///
/// # Panics
/// Panics when `spill_root` cannot be read or still holds any entry.
fn assert_spill_empty(spill_root: &Path, failure: &str) {
    assert_eq!(
        std::fs::read_dir(spill_root).expect("read spill").count(),
        0,
        "no leftover temp files after {failure}"
    );
}

/// Repeated file rolling from wide batches and mid-rewrite cancellation under
/// output backpressure must never deadlock while returning Forge scratch to zero.
#[tokio::test]
async fn vortex_rewrite_wide_batch_rolling_and_cancellation_do_not_deadlock() {
    /// Test [`RewriteObserver`] that cancels its token on the first opened output file.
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
    let schema = ts_string_schema("payload");
    let arrow_schema = Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

    let rows = 10_240_usize;
    let rows_i64 = i64::try_from(rows).expect("rows fits i64");
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let payloads: Vec<String> = (0..rows)
        .map(|_| xorshift_payload(&mut state, 16))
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

    let table = local_table(
        schema.clone(),
        UnboundPartitionSpec::builder().build(),
        SortOrder::unsorted_order(),
        dir.path(),
        FormatVersion::V2,
        "wide",
    );
    let plan = single_file_plan(u, len, schema);
    let policy = test_policy(&table, 16 * 1024);

    let attempt1 = Uuid::now_v7();
    let (_observer1, ctx1, forge1) = observed_context(attempt1, spill.path(), 128 * 1024 * 1024);
    let out = tokio::time::timeout(
        Duration::from_secs(15),
        rewrite_vortex_plan(rewrite_params(
            &plan, &table, &policy, tenant, attempt1, &ctx1,
        )),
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
        rewrite_vortex_plan(rewrite_params(
            &plan, &table, &policy, tenant, attempt2, &ctx2,
        )),
    )
    .await
    .expect("cancellation under output backpressure must not deadlock");
    assert!(matches!(cancelled, Err(ForgeError::Shutdown)));
    assert_eq!(forge2.scratch().used(), 0);
}

/// Sibling plans in one attempt must allocate distinct attempt-wide
/// `logical_ordinal`s so [`ForgeRewriteObserver`] retains every plan's outputs.
#[tokio::test]
async fn vortex_rewrite_sibling_plans_keep_distinct_attempt_wide_ordinals() {
    let dir = tempfile::tempdir().expect("tempdir");
    let spill = tempfile::tempdir().expect("spill");
    let tenant = test_tenant();
    let attempt_id = Uuid::now_v7();
    let schema = ts_schema();
    let arrow_schema = Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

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

    let table = local_table(
        schema.clone(),
        UnboundPartitionSpec::builder().build(),
        SortOrder::unsorted_order(),
        dir.path(),
        FormatVersion::V2,
        "siblings",
    );
    let policy = test_policy(&table, 64 * 1024 * 1024);
    let (observer, context, _forge) = observed_context(attempt_id, spill.path(), 64 * 1024 * 1024);
    let plan_a = single_file_plan(u1, l1, schema.clone());
    let plan_b = single_file_plan(u2, l2, schema);

    let out_a = rewrite_vortex_plan(rewrite_params(
        &plan_a, &table, &policy, tenant, attempt_id, &context,
    ))
    .await
    .expect("plan A");
    let out_b = rewrite_vortex_plan(rewrite_params(
        &plan_b, &table, &policy, tenant, attempt_id, &context,
    ))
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

/// Temporary Vortex outputs must charge the process scratch ledger and clean up
/// all files and charges on write and upload failures.
#[tokio::test]
async fn vortex_rewrite_charges_scratch_and_cleans_up_on_write_and_upload_failures() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tenant = test_tenant();
    let schema = ts_string_schema("payload");
    let arrow_schema = Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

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

    let table = local_table(
        schema.clone(),
        UnboundPartitionSpec::builder().build(),
        SortOrder::unsorted_order(),
        dir.path(),
        FormatVersion::V2,
        "scratch",
    );
    let plan = single_file_plan(u, len, schema);
    let policy = test_policy(&table, 64 * 1024 * 1024);

    let spill1 = tempfile::tempdir().expect("spill1");
    let attempt1 = Uuid::now_v7();
    let (_observer1, ctx1, forge1) = observed_context(attempt1, spill1.path(), 128);
    let write_err = rewrite_vortex_plan(rewrite_params(
        &plan, &table, &policy, tenant, attempt1, &ctx1,
    ))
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
    assert_spill_empty(spill1.path(), "write failure");

    let spill2 = tempfile::tempdir().expect("spill2");
    let attempt2 = Uuid::now_v7();
    let (_observer2, ctx2, forge2) = observed_context(attempt2, spill2.path(), 64 * 1024 * 1024);
    let blocking_file = dir.path().join("data").join("forge");
    std::fs::create_dir_all(blocking_file.parent().expect("parent")).expect("mkdir");
    std::fs::write(&blocking_file, b"not-a-directory").expect("block dir");
    let upload_err = rewrite_vortex_plan(rewrite_params(
        &plan, &table, &policy, tenant, attempt2, &ctx2,
    ))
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
    assert_spill_empty(spill2.path(), "upload failure");
}

/// String partition values containing reserved characters (`?`, `#`, `//`, `..`)
/// must be escaped through Iceberg's `PartitionSpec::partition_to_path` and pass
/// [`ForgeOutputIdentity::validate`].
#[tokio::test]
async fn vortex_rewrite_escapes_reserved_partition_characters_and_validates_identity() {
    let dir = tempfile::tempdir().expect("tempdir");
    let spill = tempfile::tempdir().expect("spill");
    let tenant = test_tenant();
    let attempt_id = Uuid::now_v7();
    let schema = ts_string_schema("region");
    let arrow_schema = Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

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
    let table = local_table(
        schema.clone(),
        spec,
        SortOrder::unsorted_order(),
        dir.path(),
        FormatVersion::V2,
        "reserved",
    );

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
    let (_observer, context, _forge) = observed_context(attempt_id, spill.path(), 64 * 1024 * 1024);

    let outputs = rewrite_vortex_plan(rewrite_params(
        &plan, &table, &policy, tenant, attempt_id, &context,
    ))
    .await
    .expect("reserved partition strings must compact cleanly");

    assert_eq!(
        outputs.len(),
        3,
        "each distinct reserved partition value gets an output"
    );
    let forge_root = bifrost_storage::catalog::layout::forge_data_root(table.metadata().location());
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
    let mut expected_values: Vec<String> = reserved_values.into_iter().map(str::to_owned).collect();
    expected_values.sort();
    assert_eq!(seen_values, expected_values);
}

/// Multi-file parallel scan, parallel sort, and parallel Vortex writer
/// pipelines must preserve every row and v3 row-lineage tuple, sort each
/// output file by the Iceberg sort order, emit distinct [`ForgeOutputIdentity`]
/// writer keys, respect `MAX_OPEN_PARTITION_WRITERS`, and leave zero scratch
/// bytes behind.
#[tokio::test]
async fn vortex_rewrite_parallel_scan_sort_and_writers_preserve_rows_and_sort_order() {
    let dir = tempfile::tempdir().expect("tempdir");
    let spill = tempfile::tempdir().expect("spill");
    let tenant = test_tenant();
    let attempt_id = Uuid::now_v7();
    let schema = ts_string_schema("payload");

    let rows_per_file = 512_usize;
    let first_row_id = |file_idx: usize| i64::try_from(file_idx * rows_per_file).expect("fits i64");
    let data_seq = |file_idx: usize| i64::try_from(file_idx + 1).expect("fits i64");
    let (tasks, file_ts) = write_descending_payload_fixtures(
        dir.path(),
        tenant,
        &schema,
        (8, rows_per_file),
        0xD1B5_4A32_D192_ED03,
        |file_idx| (Some(first_row_id(file_idx)), Some(data_seq(file_idx))),
    );
    let mut expected: Vec<(i64, i64, i64)> = Vec::new();
    for (file_idx, ts_vals) in file_ts.iter().enumerate() {
        for (row_id, ts) in (first_row_id(file_idx)..).zip(ts_vals) {
            expected.push((*ts, row_id, data_seq(file_idx)));
        }
    }

    let sort_order = ascending_sort(&schema, 1);
    let table = local_table(
        schema,
        UnboundPartitionSpec::builder().build(),
        sort_order,
        dir.path(),
        FormatVersion::V3,
        "parallel_vortex",
    );
    let mut plan = CompactionPlan::new(FileGroup::new(tasks), "main", 1);
    plan.file_group.executor_parallelism = 4;
    let policy = test_policy(&table, 64 * 1024);
    let (_observer, context, forge) = observed_context(attempt_id, spill.path(), 128 * 1024 * 1024);

    let metrics = Arc::new(RewriteExecutionMetrics::default());
    let outputs = rewrite_vortex_plan_inner(
        rewrite_params(&plan, &table, &policy, tenant, attempt_id, &context),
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

    let forge_root = bifrost_storage::catalog::layout::forge_data_root(table.metadata().location());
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
        observed.extend(read_sorted_lineage(df.file_path(), tenant).await);
    }
    observed.sort_unstable();
    expected.sort_unstable();
    assert_eq!(observed, expected);
}

/// A single-group Vortex rewrite (`plan_input_bytes <= 1.5× target`) routes
/// parallel scan/sort partitions into one writer with a `1.5×` soft rolling
/// trigger on [`BifrostVortexWriter::estimated_size`].
#[tokio::test]
async fn vortex_rewrite_single_group_soft_ceiling_avoids_stubs_and_rolls_above_ceiling() {
    let dir = tempfile::tempdir().expect("tempdir");
    let spill = tempfile::tempdir().expect("spill");
    let tenant = test_tenant();
    let schema = ts_string_schema("payload");

    let file_count = 4_usize;
    let (tasks, _) = write_descending_payload_fixtures(
        dir.path(),
        tenant,
        &schema,
        (file_count, 512),
        0xCAFE_BABE_1234_5678,
        |_| (None, Some(1)),
    );
    let total_input_bytes: u64 = tasks.iter().map(|task| task.length).sum();

    let sort_order = ascending_sort(&schema, 1);
    let table = local_table(
        schema,
        UnboundPartitionSpec::builder().build(),
        sort_order,
        dir.path(),
        FormatVersion::V2,
        "soft_ceiling",
    );

    let target_120 = total_input_bytes * 100 / 120;
    let policy_single = test_policy(&table, target_120);
    let mut plan_single = CompactionPlan::new(FileGroup::new(tasks), "main", 1);
    plan_single.file_group.executor_parallelism = 4;
    let attempt_single = Uuid::now_v7();
    let (_observer_single, ctx_single, forge_single) =
        observed_context(attempt_single, spill.path(), 128 * 1024 * 1024);
    let metrics_single = Arc::new(RewriteExecutionMetrics::default());
    let outputs_single = rewrite_vortex_plan_inner(
        rewrite_params(
            &plan_single,
            &table,
            &policy_single,
            tenant,
            attempt_single,
            &ctx_single,
        ),
        Some(Arc::clone(&metrics_single)),
    )
    .await
    .expect("single-group rewrite succeeds");
    assert_eq!(metrics_single.scan_partitions.load(Ordering::SeqCst), 4);
    assert_eq!(metrics_single.writer_workers.load(Ordering::SeqCst), 1);
    assert_eq!(outputs_single.len(), 1);
    assert!(outputs_single[0].file_size_in_bytes() > target_120);
    assert!(outputs_single[0].file_size_in_bytes() <= target_120 * 3 / 2);
    assert_eq!(forge_single.scratch().used(), 0);

    let src_expand_schema = ts_float_schema(0, &PrimitiveType::Float);
    let dst_expand_schema = ts_float_schema(1, &PrimitiveType::Double);
    let expand_rows_per_file = 32_768_usize;
    let expand_tasks = write_expanding_float_fixtures(
        dir.path(),
        tenant,
        &src_expand_schema,
        file_count,
        expand_rows_per_file,
    );
    let total_expand_input_bytes: u64 = expand_tasks.iter().map(|task| task.length).sum();

    let expand_sort = ascending_sort(&dst_expand_schema, 2);
    let expand_table = local_table(
        dst_expand_schema,
        UnboundPartitionSpec::builder().build(),
        expand_sort,
        dir.path(),
        FormatVersion::V2,
        "soft_ceiling_expand",
    );

    let target_expand = total_expand_input_bytes * 2 / 3 + 1;
    let policy_expand = test_policy(&expand_table, target_expand);
    let mut plan_expand = CompactionPlan::new(FileGroup::new(expand_tasks), "main", 1);
    plan_expand.file_group.executor_parallelism = 4;
    let attempt_expand = Uuid::now_v7();
    let (_observer_expand, ctx_expand, forge_expand) =
        observed_context(attempt_expand, spill.path(), 128 * 1024 * 1024);
    let metrics_expand = Arc::new(RewriteExecutionMetrics::default());
    let outputs_expand = rewrite_vortex_plan_inner(
        rewrite_params(
            &plan_expand,
            &expand_table,
            &policy_expand,
            tenant,
            attempt_expand,
            &ctx_expand,
        ),
        Some(Arc::clone(&metrics_expand)),
    )
    .await
    .expect("expanding single-group rewrite succeeds");
    assert_eq!(metrics_expand.writer_workers.load(Ordering::SeqCst), 1);
    assert!(
        outputs_expand.len() >= 2,
        "single-group output expanding past 1.5× target must roll into multiple files, got {}",
        outputs_expand.len()
    );
    let total_rows: u64 = outputs_expand.iter().map(DataFile::record_count).sum();
    assert_eq!(total_rows, (file_count * expand_rows_per_file) as u64);
    assert_eq!(forge_expand.scratch().used(), 0);
}

/// Unsorted Vortex compaction (`sort_exprs.is_empty()`) takes the sort-free
/// stream-merge fast path without invoking `SortExec` while producing valid
/// [`bifrost_storage::vortex::SealedRun`] files preserving every row and null bit.
#[tokio::test]
async fn vortex_rewrite_sort_free_fast_path_preserves_exact_rows_without_sort_exec() {
    let dir = tempfile::tempdir().expect("tempdir");
    let spill = tempfile::tempdir().expect("spill");
    let tenant = DataTenantId::new_v7();
    let file_io = FileIOBuilder::new(Arc::new(LocalFsStorageFactory)).build();

    let iceberg_schema = Arc::new(
        IcebergSchema::builder()
            .with_fields(vec![
                Arc::new(NestedField::required(
                    1,
                    "ts",
                    Type::Primitive(PrimitiveType::Long),
                )),
                Arc::new(NestedField::optional(
                    2,
                    "payload",
                    Type::Primitive(PrimitiveType::String),
                )),
            ])
            .build()
            .expect("iceberg schema"),
    );
    let (tasks, mut expected_rows) =
        write_unsorted_nullable_fixtures(dir.path(), tenant, &iceberg_schema);

    let table_root = format!("file://{}", dir.path().display());
    let metadata = Arc::new(
        TableMetadataBuilder::new(
            (*iceberg_schema).clone(),
            UnboundPartitionSpec::builder().build(),
            SortOrder::unsorted_order(),
            table_root,
            FormatVersion::V2,
            HashMap::new(),
        )
        .expect("metadata builder")
        .build()
        .expect("metadata")
        .metadata,
    );
    let table = Table::builder()
        .file_io(file_io)
        .metadata_location(format!("file://{}/metadata/v1.json", dir.path().display()))
        .metadata(metadata)
        .identifier(TableIdent::from_strs(["ns", "sort_free_fast_path"]).expect("ident"))
        .readonly(true)
        .runtime(iceberg::Runtime::current())
        .disable_cache()
        .build()
        .expect("table");

    let policy = test_policy(&table, 64 * 1024 * 1024);
    let mut plan = CompactionPlan::new(FileGroup::new(tasks), "main", 1);
    plan.file_group.executor_parallelism = 4;
    let attempt = Uuid::now_v7();
    let (_observer, ctx, forge) = observed_context(attempt, spill.path(), 128 * 1024 * 1024);
    let metrics = Arc::new(RewriteExecutionMetrics::default());
    let outputs = rewrite_vortex_plan_inner(
        rewrite_params(&plan, &table, &policy, tenant, attempt, &ctx),
        Some(Arc::clone(&metrics)),
    )
    .await
    .expect("sort-free rewrite succeeds");

    assert!(
        !metrics.used_sort_exec.load(Ordering::Relaxed),
        "unsorted compaction must bypass DataFusion SortExec"
    );
    assert_eq!(outputs.len(), 1);
    assert_eq!(forge.scratch().used(), 0);

    let mut actual_rows = read_sealed_rows(&outputs, tenant);
    expected_rows.sort();
    actual_rows.sort();
    assert_eq!(actual_rows, expected_rows);
}

/// Reading a Vortex input file sealed for a different tenant must be refused by
/// [`VortexSeal::read_schema`] before producing any compacted output.
#[tokio::test]
async fn vortex_rewrite_refuses_foreign_tenant_seal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let spill = tempfile::tempdir().expect("spill");
    let sealing_tenant = test_tenant();
    let reading_tenant = test_tenant();
    assert_ne!(sealing_tenant, reading_tenant);

    let schema = IcebergSchema::builder()
        .with_schema_id(0)
        .with_fields(vec![Arc::new(NestedField::required(
            1,
            "ts",
            Type::Primitive(PrimitiveType::Timestamp),
        ))])
        .build()
        .expect("schema");
    let arrow_schema = Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));
    let batch = RecordBatch::try_new(
        arrow_schema,
        vec![Arc::new(TimestampMicrosecondArray::from(vec![1000]))],
    )
    .expect("batch");
    let path = dir.path().join("foreign.vortex");
    let uri = path.to_string_lossy().into_owned();
    let len = write_vortex_fixture(&path, &batch, sealing_tenant, &uri);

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
        .identifier(TableIdent::from_strs(["ns", "seal_refusal"]).expect("ident"))
        .readonly(true)
        .runtime(iceberg::Runtime::current())
        .disable_cache()
        .build()
        .expect("table");

    let plan = CompactionPlan::new(
        FileGroup::new(vec![vortex_scan_task(
            uri,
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
    let attempt_id = Uuid::now_v7();
    let observer = Arc::new(ForgeRewriteObserver::new());
    let cancel = CancellationToken::new();
    let (ctx, forge) = test_managed_context(
        attempt_id,
        &cancel,
        Arc::clone(&observer) as Arc<dyn RewriteObserver>,
        spill.path(),
        64 * 1024 * 1024,
    );

    let err = rewrite_vortex_plan(VortexRewriteParams {
        plan: &plan,
        table: &table,
        policy: &policy,
        tenant: reading_tenant,
        attempt_id,
        context: &ctx,
        time_column: "ts",
        bloom_columns: &[],
    })
    .await;
    assert!(
        matches!(err, Err(ForgeError::Catalog(_))),
        "foreign tenant seal must be rejected, got {err:?}"
    );
    assert!(observer.outputs().is_empty());
    assert_eq!(forge.scratch().used(), 0);
}

/// Reads every Variant `v` value as JSON and every `uid` payload from one output.
async fn read_variant_jsons_and_uids(
    path: &str,
    tenant: DataTenantId,
) -> (Vec<String>, Vec<Vec<u8>>) {
    let mut jsons = Vec::new();
    let mut uids = Vec::new();
    for b in read_vortex_batches(path, tenant).await {
        let variant = VariantArray::try_new(b.column_by_name("v").expect("v").as_ref())
            .expect("variant storage");
        let logical: ArrayRef = unshred_variant(&variant).expect("unshred").into();
        jsons.extend(
            variant_to_json(&logical)
                .expect("json")
                .iter()
                .map(|v| v.expect("non-null").to_owned()),
        );
        let uid_col = b
            .column_by_name("uid")
            .expect("uid")
            .as_any()
            .downcast_ref::<BinaryArray>()
            .expect("storage_schema maps FixedSizeBinary to Binary");
        for row in 0..b.num_rows() {
            uids.push(uid_col.value(row).to_vec());
        }
    }
    (jsons, uids)
}

/// Compacting multiple Vortex files with Variant columns and `FixedSizeBinary`
/// columns must combine shredded Variant layouts across source footers, map
/// `FixedSizeBinary` through `storage_schema` to `Binary`, and preserve all
/// Variant JSON values and binary payloads in the compacted output.
#[tokio::test]
async fn vortex_rewrite_shreds_combined_variant_and_preserves_fixed_size_binary() {
    let dir = tempfile::tempdir().expect("tempdir");
    let spill = tempfile::tempdir().expect("spill");
    let tenant = test_tenant();
    let attempt_id = Uuid::now_v7();

    let schema = IcebergSchema::builder()
        .with_schema_id(0)
        .with_fields(vec![
            ts_field(),
            Arc::new(NestedField::optional(2, "v", Type::Variant(VariantType))),
            Arc::new(NestedField::required(
                3,
                "uid",
                Type::Primitive(PrimitiveType::Fixed(16)),
            )),
        ])
        .build()
        .expect("schema");
    let arrow_schema = Arc::new(iceberg::arrow::schema_to_arrow_schema(&schema).expect("arrow"));

    let make_source_batch = |ts_vals: [i64; 2], json: [&str; 2], byte_fill: [u8; 2]| {
        let json_arr: ArrayRef = Arc::new(StringArray::from(json.to_vec()));
        let variant: ArrayRef = json_to_variant(&json_arr).expect("variant").into();
        let variant = cast(&variant, arrow_schema.field(1).data_type()).expect("variant storage");
        let uid = FixedSizeBinaryArray::try_from_iter(
            byte_fill
                .iter()
                .map(|b| vec![*b; 16])
                .collect::<Vec<_>>()
                .into_iter(),
        )
        .expect("fixed size binary");
        RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![
                Arc::new(TimestampMicrosecondArray::from(ts_vals.to_vec())),
                variant,
                Arc::new(uid),
            ],
        )
        .expect("source batch")
    };

    let b1 = make_source_batch([1000, 2000], [r#"{"a":1}"#, r#"{"a":2}"#], [0xAA, 0xBB]);
    let b2 = make_source_batch([3000, 4000], [r#"{"b":"x"}"#, r#"{"b":"y"}"#], [0xCC, 0xDD]);
    let p1 = dir.path().join("var_1.vortex");
    let p2 = dir.path().join("var_2.vortex");
    let u1 = p1.to_string_lossy().into_owned();
    let u2 = p2.to_string_lossy().into_owned();
    let l1 = write_vortex_fixture(&p1, &b1, tenant, &u1);
    let l2 = write_vortex_fixture(&p2, &b2, tenant, &u2);

    let table = local_table(
        schema.clone(),
        UnboundPartitionSpec::builder().build(),
        SortOrder::unsorted_order(),
        dir.path(),
        FormatVersion::V3,
        "variant_fsb",
    );
    let plan = CompactionPlan::new(
        FileGroup::new(vec![
            vortex_scan_task(u1, l1, Arc::new(schema.clone()), None, None, None, None),
            vortex_scan_task(u2, l2, Arc::new(schema), None, None, None, None),
        ]),
        "main",
        1,
    );
    let policy = test_policy(&table, 64 * 1024 * 1024);
    let (_observer, ctx, forge) = observed_context(attempt_id, spill.path(), 64 * 1024 * 1024);

    let outputs = rewrite_vortex_plan(rewrite_params(
        &plan, &table, &policy, tenant, attempt_id, &ctx,
    ))
    .await
    .expect("variant + fixed-size-binary rewrite succeeds");
    assert_eq!(outputs.len(), 1);
    assert_eq!(forge.scratch().used(), 0);

    let (mut jsons, mut uids) = read_variant_jsons_and_uids(outputs[0].file_path(), tenant).await;
    jsons.sort();
    assert_eq!(
        jsons,
        vec![r#"{"a":1}"#, r#"{"a":2}"#, r#"{"b":"x"}"#, r#"{"b":"y"}"#]
    );
    uids.sort();
    assert_eq!(
        uids,
        vec![
            vec![0xAA; 16],
            vec![0xBB; 16],
            vec![0xCC; 16],
            vec![0xDD; 16],
        ]
    );
}

/// Smoke check that `Schema::fields` with `PARQUET_FIELD_ID` compiles cleanly
/// against `storage_schema`.
#[test]
fn storage_schema_preserves_field_ids() {
    let schema = Schema::new(vec![
        Field::new("id", DataType::Int64, false).with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            "1".to_owned(),
        )])),
        Field::new("fixed", DataType::FixedSizeBinary(16), true).with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            "2".to_owned(),
        )])),
    ]);
    let physical = storage_schema(&schema);
    assert_eq!(physical.field(1).data_type(), &DataType::Binary);
    assert_eq!(
        physical.field(1).metadata().get(PARQUET_FIELD_ID),
        Some(&"2".to_owned())
    );
}

/// Counting and optionally parking Iceberg [`iceberg::io::Storage`] seam for
/// Variant preflight cancellation tests.
#[derive(Debug, Clone)]
struct VariantPreflightProbeStorage {
    /// Total source metadata/reader/read attempts observed.
    source_accesses: Arc<std::sync::atomic::AtomicUsize>,
    /// Optional gate that parks the first `reader()` call until released.
    park: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
}

impl serde::Serialize for VariantPreflightProbeStorage {
    fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom(
            "VariantPreflightProbeStorage is in-process test only",
        ))
    }
}

impl<'de> serde::Deserialize<'de> for VariantPreflightProbeStorage {
    fn deserialize<D: serde::Deserializer<'de>>(_deserializer: D) -> Result<Self, D::Error> {
        Err(serde::de::Error::custom(
            "VariantPreflightProbeStorage is in-process test only",
        ))
    }
}

#[async_trait::async_trait]
#[typetag::serde]
impl iceberg::io::Storage for VariantPreflightProbeStorage {
    async fn exists(&self, _path: &str) -> iceberg::Result<bool> {
        self.source_accesses.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }

    async fn metadata(&self, _path: &str) -> iceberg::Result<iceberg::io::FileMetadata> {
        self.source_accesses.fetch_add(1, Ordering::SeqCst);
        Err(iceberg::Error::new(
            iceberg::ErrorKind::Unexpected,
            "injected footer metadata failure",
        ))
    }

    async fn read(&self, _path: &str) -> iceberg::Result<bytes::Bytes> {
        self.source_accesses.fetch_add(1, Ordering::SeqCst);
        Err(iceberg::Error::new(
            iceberg::ErrorKind::Unexpected,
            "injected footer read failure",
        ))
    }

    async fn reader(&self, _path: &str) -> iceberg::Result<Box<dyn FileRead>> {
        let ordinal = self.source_accesses.fetch_add(1, Ordering::SeqCst);
        if ordinal == 0
            && let Some((parked, release)) = &self.park
        {
            parked.notify_one();
            release.notified().await;
        }
        Err(iceberg::Error::new(
            iceberg::ErrorKind::Unexpected,
            "injected footer open failure",
        ))
    }

    async fn write(&self, _path: &str, _bs: bytes::Bytes) -> iceberg::Result<()> {
        Err(iceberg::Error::new(
            iceberg::ErrorKind::Unexpected,
            "unexpected write in Variant preflight probe",
        ))
    }

    async fn writer(&self, _path: &str) -> iceberg::Result<Box<dyn iceberg::io::FileWrite>> {
        Err(iceberg::Error::new(
            iceberg::ErrorKind::Unexpected,
            "unexpected writer in Variant preflight probe",
        ))
    }

    async fn delete(&self, _path: &str) -> iceberg::Result<()> {
        Ok(())
    }

    async fn delete_prefix(&self, _path: &str) -> iceberg::Result<()> {
        Ok(())
    }

    async fn delete_stream(
        &self,
        _paths: futures_util::stream::BoxStream<'static, String>,
    ) -> iceberg::Result<()> {
        Ok(())
    }

    async fn list(
        &self,
        _path: &str,
        _recursive: bool,
    ) -> iceberg::Result<
        futures_util::stream::BoxStream<'static, iceberg::Result<iceberg::io::ListEntry>>,
    > {
        Ok(Box::pin(futures_util::stream::empty()))
    }

    fn new_input(&self, path: &str) -> iceberg::Result<iceberg::io::InputFile> {
        Ok(iceberg::io::InputFile::new(
            Arc::new(self.clone()),
            path.to_owned(),
        ))
    }

    fn new_output(&self, path: &str) -> iceberg::Result<iceberg::io::OutputFile> {
        Ok(iceberg::io::OutputFile::new(
            Arc::new(self.clone()),
            path.to_owned(),
        ))
    }
}

/// [`iceberg::io::StorageFactory`] constructing [`VariantPreflightProbeStorage`].
#[derive(Debug, Clone)]
struct VariantPreflightProbeStorageFactory {
    /// Underlying probe storage cloned into the built `FileIO`.
    storage: VariantPreflightProbeStorage,
}

impl serde::Serialize for VariantPreflightProbeStorageFactory {
    fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom(
            "VariantPreflightProbeStorageFactory is in-process test only",
        ))
    }
}

impl<'de> serde::Deserialize<'de> for VariantPreflightProbeStorageFactory {
    fn deserialize<D: serde::Deserializer<'de>>(_deserializer: D) -> Result<Self, D::Error> {
        Err(serde::de::Error::custom(
            "VariantPreflightProbeStorageFactory is in-process test only",
        ))
    }
}

#[typetag::serde]
impl iceberg::io::StorageFactory for VariantPreflightProbeStorageFactory {
    fn build(
        &self,
        _config: &iceberg::io::StorageConfig,
    ) -> iceberg::Result<Arc<dyn iceberg::io::Storage>> {
        Ok(Arc::new(self.storage.clone()))
    }
}

/// Test [`RewriteObserver`] counting terminal `Cancelled` and `OutputOpened` events.
#[derive(Debug, Default)]
struct CountingCancelObserver {
    /// Number of [`RewriteEvent::Cancelled`] notifications observed.
    cancelled: std::sync::atomic::AtomicUsize,
    /// Number of [`RewriteEvent::OutputOpened`] notifications observed.
    outputs_opened: std::sync::atomic::AtomicUsize,
}

impl RewriteObserver for CountingCancelObserver {
    fn on_event(&self, event: RewriteEvent) {
        match event {
            RewriteEvent::Cancelled { .. } => {
                self.cancelled.fetch_add(1, Ordering::SeqCst);
            }
            RewriteEvent::OutputOpened { .. } => {
                self.outputs_opened.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }
    }
}

/// Builds a Variant-column [`Table`], [`CompactionPlan`], and [`ForgeTablePolicy`]
/// wired to `storage` for preflight cancellation tests.
fn variant_preflight_fixture(
    root: &Path,
    storage: VariantPreflightProbeStorage,
) -> (Table, CompactionPlan, ForgeTablePolicy) {
    let schema = IcebergSchema::builder()
        .with_schema_id(0)
        .with_fields(vec![
            Arc::new(NestedField::required(
                1,
                "ts",
                Type::Primitive(PrimitiveType::Timestamp),
            )),
            Arc::new(NestedField::optional(2, "v", Type::Variant(VariantType))),
        ])
        .build()
        .expect("variant schema");
    let metadata = TableMetadataBuilder::new(
        schema.clone(),
        UnboundPartitionSpec::builder().build(),
        SortOrder::unsorted_order(),
        root.to_string_lossy().into_owned(),
        FormatVersion::V3,
        HashMap::new(),
    )
    .expect("metadata builder")
    .build()
    .expect("metadata")
    .metadata;
    let file_io =
        FileIOBuilder::new(Arc::new(VariantPreflightProbeStorageFactory { storage })).build();
    let table = Table::builder()
        .file_io(file_io)
        .metadata(metadata)
        .identifier(TableIdent::from_strs(["ns", "variant_cancel"]).expect("ident"))
        .readonly(true)
        .runtime(iceberg::Runtime::current())
        .disable_cache()
        .build()
        .expect("table");
    let source_path = root
        .join("missing_source.vortex")
        .to_string_lossy()
        .into_owned();
    let plan = CompactionPlan::new(
        FileGroup::new(vec![vortex_scan_task(
            source_path,
            4096,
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
    (table, plan, policy)
}

/// An attempt cancelled before the first poll of [`rewrite_vortex_plan`] must
/// never open any source file during Variant preflight, must emit one
/// [`RewriteEvent::Cancelled`], return [`ForgeError::Shutdown`], open zero
/// outputs, and leave scratch at zero, whereas the same fixture uncancelled
/// must reach the source footer open.
#[tokio::test]
async fn vortex_rewrite_cancelled_before_variant_preflight_never_opens_source() {
    let dir = tempfile::tempdir().expect("tempdir");
    let spill = tempfile::tempdir().expect("spill");
    let tenant = test_tenant();
    let accesses = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (table, plan, policy) = variant_preflight_fixture(
        dir.path(),
        VariantPreflightProbeStorage {
            source_accesses: Arc::clone(&accesses),
            park: None,
        },
    );

    let attempt_cancelled = Uuid::now_v7();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let observer = Arc::new(CountingCancelObserver::default());
    let (ctx, forge) = test_managed_context(
        attempt_cancelled,
        &cancel,
        Arc::clone(&observer) as Arc<dyn RewriteObserver>,
        spill.path(),
        64 * 1024 * 1024,
    );

    let result = rewrite_vortex_plan(VortexRewriteParams {
        plan: &plan,
        table: &table,
        policy: &policy,
        tenant,
        attempt_id: attempt_cancelled,
        context: &ctx,
        time_column: "ts",
        bloom_columns: &[],
    })
    .await;

    assert!(
        matches!(result, Err(ForgeError::Shutdown)),
        "cancelled Variant preflight must return ForgeError::Shutdown, got {result:?}"
    );
    assert_eq!(
        accesses.load(Ordering::SeqCst),
        0,
        "cancelled Variant preflight must perform zero source reads"
    );
    assert_eq!(
        observer.cancelled.load(Ordering::SeqCst),
        1,
        "cancelled Variant preflight must emit exactly one Cancelled event"
    );
    assert_eq!(
        observer.outputs_opened.load(Ordering::SeqCst),
        0,
        "cancelled Variant preflight must open zero outputs"
    );
    assert_eq!(
        forge.scratch().used(),
        0,
        "cancelled Variant preflight must leave scratch at baseline"
    );

    // Control: the same fixture uncancelled must actually reach the source footer open.
    let attempt_control = Uuid::now_v7();
    let cancel_control = CancellationToken::new();
    let observer_control = Arc::new(CountingCancelObserver::default());
    let (ctx_control, forge_control) = test_managed_context(
        attempt_control,
        &cancel_control,
        Arc::clone(&observer_control) as Arc<dyn RewriteObserver>,
        spill.path(),
        64 * 1024 * 1024,
    );
    let control_result = rewrite_vortex_plan(VortexRewriteParams {
        plan: &plan,
        table: &table,
        policy: &policy,
        tenant,
        attempt_id: attempt_control,
        context: &ctx_control,
        time_column: "ts",
        bloom_columns: &[],
    })
    .await;

    assert!(
        matches!(control_result, Err(ForgeError::Catalog(_))),
        "uncancelled control must reach footer open failure as ForgeError::Catalog, got {control_result:?}"
    );
    assert!(
        accesses.load(Ordering::SeqCst) >= 1,
        "uncancelled control must reach source footer open"
    );
    assert_eq!(
        observer_control.cancelled.load(Ordering::SeqCst),
        0,
        "uncancelled control must emit zero Cancelled events"
    );
    assert_eq!(forge_control.scratch().used(), 0);
}

/// Cancelling an attempt while Variant preflight is parked on a pending source
/// open must stop waiting immediately before the open unblocks, emitting one
/// [`RewriteEvent::Cancelled`], returning [`ForgeError::Shutdown`], performing
/// no additional source reads or outputs, and leaving scratch at zero.
#[tokio::test]
async fn vortex_rewrite_cancelled_during_variant_preflight_stops_waiting() {
    let dir = tempfile::tempdir().expect("tempdir");
    let spill = tempfile::tempdir().expect("spill");
    let tenant = test_tenant();
    let accesses = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let parked = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (table, plan, policy) = variant_preflight_fixture(
        dir.path(),
        VariantPreflightProbeStorage {
            source_accesses: Arc::clone(&accesses),
            park: Some((Arc::clone(&parked), Arc::clone(&release))),
        },
    );

    let attempt_id = Uuid::now_v7();
    let cancel = CancellationToken::new();
    let observer = Arc::new(CountingCancelObserver::default());
    let (ctx, forge) = test_managed_context(
        attempt_id,
        &cancel,
        Arc::clone(&observer) as Arc<dyn RewriteObserver>,
        spill.path(),
        64 * 1024 * 1024,
    );

    let mut rewrite_fut = Box::pin(rewrite_vortex_plan(VortexRewriteParams {
        plan: &plan,
        table: &table,
        policy: &policy,
        tenant,
        attempt_id,
        context: &ctx,
        time_column: "ts",
        bloom_columns: &[],
    }));

    // Positively observe the first source open park before cancelling.
    let parked_notified = parked.notified();
    tokio::pin!(parked_notified);
    let early_result = tokio::select! {
        biased;
        () = &mut parked_notified => None,
        res = &mut rewrite_fut => Some(res),
    };
    assert!(
        early_result.is_none(),
        "rewrite must park in Variant preflight open before cancellation, got {early_result:?}"
    );
    assert_eq!(
        accesses.load(Ordering::SeqCst),
        1,
        "expected exactly one parked source open before cancellation"
    );

    cancel.cancel();

    let result = tokio::time::timeout(Duration::from_secs(2), rewrite_fut)
        .await
        .expect("rewrite_vortex_plan must stop waiting on parked Variant preflight open after cancellation");

    assert!(
        matches!(result, Err(ForgeError::Shutdown)),
        "cancelled in-flight Variant preflight must return ForgeError::Shutdown, got {result:?}"
    );
    assert_eq!(
        observer.cancelled.load(Ordering::SeqCst),
        1,
        "cancelled in-flight Variant preflight must emit exactly one Cancelled event"
    );
    assert_eq!(
        accesses.load(Ordering::SeqCst),
        1,
        "cancelled in-flight Variant preflight must perform no further source reads"
    );
    assert_eq!(
        observer.outputs_opened.load(Ordering::SeqCst),
        0,
        "cancelled in-flight Variant preflight must open zero outputs"
    );
    assert_eq!(forge.scratch().used(), 0);

    release.notify_waiters();
}
