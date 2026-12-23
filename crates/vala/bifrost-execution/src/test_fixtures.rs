//! Fixtures shared by execution's tests and by Oracle's tests of the same
//! objects: the fixture tenant and warehouse, the nested Struct, Variant, and
//! span-event fixture rows in Parquet and Vortex, and [`HotTable`], one fixture
//! object served as table `t` through the production hot leaf.

use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, AsArray, Int64Array, ListArray, RecordBatch, StringArray, StructArray,
    TimestampMicrosecondArray,
};
use arrow::buffer::OffsetBuffer;
use arrow::datatypes::{DataType, Field, Int64Type, Schema, SchemaRef};
use bytes::Bytes;
use datafusion::catalog::Session;
use datafusion::config::ConfigOptions;
use datafusion::datasource::{TableProvider, TableType};
use datafusion::error::Result as DataFusionResult;
use datafusion::logical_expr::Expr;
use datafusion::physical_expr::projection::ProjectionExpr;
use datafusion::physical_plan::ExecutionPlan;
use parquet::arrow::ArrowWriter;
use parquet::file::properties::WriterProperties;
use parquet_variant_compute::{ShreddedSchemaBuilder, json_to_variant, shred_variant};
use serde_json::Value;
use wyrd_queue::variant::variant_cell_to_json;
use wyrd_spec::DataTenantId;
use wyrd_types::variant::variant_field;

use crate::catalog::event_time::{EventTimeBoundsDefect, EventTimeStatistics};
use crate::catalog::iceberg_storage::BifrostIcebergStorage;
use crate::hot_files::{HotFileSource, HotObjects, hot_file_scan};
use crate::resources::OracleSessionShape;
use crate::storage::BifrostStorage;
use crate::vortex::tests::{LoggedStore, ReadLog};
use crate::vortex_scan::vortex_source_with_options;

/// Builds a warehouse store over a fresh temporary root, composed the way
/// an Oracle-serving node composes it.
///
/// # Panics
/// Panics when the temporary root cannot be created.
pub fn fixture_objects() -> Arc<BifrostIcebergStorage> {
    warehouse_objects(&tempfile::tempdir().expect("fixture storage root").keep())
}

/// Builds the warehouse store rooted at `root`, with the node footer cache.
pub fn warehouse_objects(root: &std::path::Path) -> Arc<BifrostIcebergStorage> {
    Arc::new(BifrostIcebergStorage::new(
        BifrostStorage::for_test(root, true),
        &format!("file://{}", root.display()),
    ))
}

/// The one tenant every fixture object is written for and read as.
pub static FIXTURE_TENANT: std::sync::LazyLock<DataTenantId> =
    std::sync::LazyLock::new(DataTenantId::new_v7);

/// The seal segments of a fixture object written without the Bifrost writer,
/// with no column statistics recorded.
///
/// # Panics
/// Panics when the seal cannot be encoded.
pub fn seal_segments(
    schema: &SchemaRef,
    object: &str,
    tenant: DataTenantId,
) -> Vec<(String, vortex::buffer::ByteBuffer)> {
    use bifrost_storage::vortex::{VortexCompressionPreset, VortexSeal, hll};

    let stats_dir = hll::encode_stats_dir_v2(&[]).expect("empty column statistics encode");
    let preset = VortexCompressionPreset::default();
    VortexSeal::new(schema, object.to_owned(), tenant, None, preset, stats_dir)
        .segments()
        .expect("fixture seal encodes")
}

/// The time column every Oracle fixture table declares.
pub const FIXTURE_TIME_COLUMN: &str = "event_time";

/// Builds the production writer recipe with a footer proving
/// [`FIXTURE_TENANT`], the way every Bifrost producer writes.
pub fn fixture_writer_properties(bloom_columns: &[String]) -> WriterProperties {
    bifrost_storage::parquet::writer_properties::bifrost_writer_properties_with_metadata(
        vec![bifrost_storage::parquet::footer::tenant_key_value(
            *FIXTURE_TENANT,
        )],
        FIXTURE_TIME_COLUMN,
        bloom_columns,
    )
}

/// The fixture warehouse under `root`, its store logging ranged reads to
/// `log`.
///
/// # Panics
/// Panics when the fixture storage is shared.
pub fn logged_warehouse(root: &std::path::Path, log: &Arc<ReadLog>) -> Arc<BifrostIcebergStorage> {
    let Ok(storage) = Arc::try_unwrap(BifrostStorage::for_test(root, true)) else {
        panic!("a fresh fixture storage is unshared");
    };
    let log = Arc::clone(log);
    let storage = storage.with_objects_for_test(|inner| Arc::new(LoggedStore { inner, log }));
    Arc::new(BifrostIcebergStorage::new(
        Arc::new(storage),
        &format!("file://{}", root.display()),
    ))
}

/// The JSON documents the fixture's Variant column holds, one per row.
///
/// Row 1 adds a residual-only key, row 2 stores `a` with a type its
/// shredded `Int64` cannot hold, and row 3 is SQL null.
const DOCUMENTS: [Option<&str>; 4] = [
    Some(r#"{"a":1,"b":"x"}"#),
    Some(r#"{"a":2,"c":true}"#),
    Some(r#"{"a":"str"}"#),
    None,
];

/// The `attributes` of every fixture event, in row order: row 0 holds
/// two events, row 1 an event with a residual-only key and one with null
/// attributes; row 2's list is null and row 3's empty.
const EVENT_ATTRIBUTES: [Option<&str>; 4] = [
    Some(r#"{"k":"v1","x":1}"#),
    Some(r#"{"k":"v2"}"#),
    Some(r#"{"x":2,"r":"only residual"}"#),
    None,
];

/// The table schema every fixture file is read against: an id, a
/// nullable Struct `s{a, b}`, a canonical unshredded Variant `v`, and
/// span-shaped `events` whose elements hold a Variant `attributes`.
pub fn logical_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new(
            "s",
            DataType::Struct(
                vec![
                    Field::new("a", DataType::Int64, false),
                    Field::new("b", DataType::Utf8, true),
                ]
                .into(),
            ),
            true,
        ),
        variant_field("v", true),
        Field::new(
            "events",
            events_type(variant_field("attributes", true)),
            true,
        ),
    ]))
}

/// The span-event shape: `List<Struct{name, attributes}>` whose element
/// is named `element`, as Iceberg names it, with `attributes` stored as
/// the given field.
fn events_type(attributes: Field) -> DataType {
    DataType::List(Arc::new(Field::new(
        "element",
        DataType::Struct(vec![Field::new("name", DataType::Utf8, true), attributes].into()),
        true,
    )))
}

/// The Variant of the JSON documents `json`, shredded on the object
/// keys and types of `shredding` when given, else unshredded.
///
/// # Panics
///
/// Panics when a document is not JSON or Arrow refuses the layout.
pub fn variant_of(json: &[Option<&str>], shredding: Option<[(&str, DataType); 2]>) -> ArrayRef {
    let text: ArrayRef = Arc::new(StringArray::from(json.to_vec()));
    let variant = json_to_variant(&text).expect("JSON documents encode");
    let Some(shredding) = shredding else {
        return variant.into();
    };
    let layout = shredding
        .iter()
        .try_fold(ShreddedSchemaBuilder::new(), |layout, (key, data_type)| {
            layout.with_path(*key, data_type)
        })
        .expect("layout")
        .build();
    shred_variant(&variant, &layout).expect("shred").into()
}

/// Writes one file holding [`DOCUMENTS`] with `v` shredded on `a: Int64`
/// and `b: Utf8`, and [`EVENT_ATTRIBUTES`] with `attributes` shredded on
/// `k: Utf8` and `x: Int64`, when `shredded`, else stored unshredded. Row 2's struct
/// is null over a placeholder child. The footer proves the fixture tenant,
/// so a hot leaf can read the file too, and fields carry the Iceberg field
/// ids `id` 1, `s` 2, `s.a` 3, `s.b` 4, `v` 5, `events` 6, its element
/// 7, `name` 8, and `attributes` 9, and the Variants the Variant
/// extension, as published files do.
///
/// # Panics
///
/// Panics when the fixture cannot be shredded or encoded.
pub fn write_file(shredded: bool) -> Bytes {
    let batch = fixture_batch(shredded);
    let mut sink = Vec::new();
    let mut writer = ArrowWriter::try_new(
        &mut sink,
        batch.schema(),
        Some(fixture_writer_properties(&[])),
    )
    .expect("writer");
    writer.write(&batch).expect("write");
    writer.close().expect("close");
    Bytes::from(sink)
}

/// The rows [`write_file`] writes, with their field IDs and Variant
/// extensions, shredded when `shredded`.
///
/// # Panics
///
/// Panics when the fixture cannot be shredded or assembled.
pub fn fixture_batch(shredded: bool) -> RecordBatch {
    let variant = variant_of(
        &DOCUMENTS,
        shredded.then_some([("a", DataType::Int64), ("b", DataType::Utf8)]),
    );
    let attributes = variant_of(
        &EVENT_ATTRIBUTES,
        shredded.then_some([("k", DataType::Utf8), ("x", DataType::Int64)]),
    );
    let id = |field: Field, id: i32| {
        let mut metadata = field.metadata().clone();
        metadata.insert(
            parquet::arrow::PARQUET_FIELD_ID_META_KEY.to_owned(),
            id.to_string(),
        );
        field.with_metadata(metadata)
    };
    let structs = StructArray::new(
        vec![
            id(Field::new("a", DataType::Int64, false), 3),
            id(Field::new("b", DataType::Utf8, true), 4),
        ]
        .into(),
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 0, 4])) as ArrayRef,
            Arc::new(StringArray::from(vec![
                Some("x"),
                Some("y"),
                None,
                Some("z"),
            ])),
        ],
        Some(vec![true, true, false, true].into()),
    );
    let element = StructArray::new(
        vec![
            id(Field::new("name", DataType::Utf8, true), 8),
            id(
                Field::new("attributes", attributes.data_type().clone(), true)
                    .with_metadata(variant_field("attributes", true).metadata().clone()),
                9,
            ),
        ]
        .into(),
        vec![
            Arc::new(StringArray::from(vec![
                Some("a"),
                Some("b"),
                Some("c"),
                None,
            ])) as ArrayRef,
            attributes,
        ],
        None,
    );
    let events = ListArray::new(
        Arc::new(id(
            Field::new("element", element.data_type().clone(), true),
            7,
        )),
        OffsetBuffer::from_lengths([2, 2, 0, 0]),
        Arc::new(element),
        Some(vec![true, true, false, true].into()),
    );
    let schema = Arc::new(Schema::new(vec![
        id(Field::new("id", DataType::Int64, false), 1),
        id(Field::new("s", structs.data_type().clone(), true), 2),
        id(
            Field::new("v", variant.data_type().clone(), true)
                .with_metadata(variant_field("v", true).metadata().clone()),
            5,
        ),
        id(Field::new("events", events.data_type().clone(), true), 6),
    ]));
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
            Arc::new(structs),
            variant,
            Arc::new(events),
        ],
    )
    .expect("fixture batch")
}

/// Renders every row of the Variant `column` as JSON.
///
/// # Panics
///
/// Panics if a row is not a renderable Variant cell.
pub fn json_rows(column: &dyn Array) -> Vec<Value> {
    (0..column.len())
        .map(|row| variant_cell_to_json(column, row).expect("renders"))
        .collect()
}

/// Plans the Parquet hot leaf over a [`HotTable`]'s one object.
///
/// Oracle owns the tenant-verified Parquet reader, so a test that serves a
/// Parquet table supplies this leaf; execution serves only Vortex objects.
pub type ParquetHotLeaf = fn(&HotTable, &ConfigOptions) -> Arc<dyn ExecutionPlan>;

/// The format of a [`HotTable`]'s one object and what scanning it needs.
enum HotFormat {
    /// A Parquet object, scanned by the caller's leaf.
    Parquet(ParquetHotLeaf),
    /// A Vortex object, with the log of its reads and the one logged
    /// warehouse, with its node caches, every scan reads through.
    Vortex {
        /// Every ranged read of the table's scans.
        reads: Arc<crate::vortex::tests::ReadLog>,
        /// The logged warehouse.
        objects: Arc<crate::catalog::iceberg_storage::BifrostIcebergStorage>,
    },
}

/// One fixture file served as table `t` through the production hot scan.
///
/// Queries plan with stock `DataFusion` over an empty `t`; the scan is then
/// swapped for the hot leaf over the fixture object, as the Oracle
/// provider's hot leaf is planned.
pub struct HotTable {
    /// Warehouse root holding the fixture object for the table's lifetime.
    root: tempfile::TempDir,
    /// The fixture object's format and scan inputs.
    format: HotFormat,
    /// The fixture object's exact size.
    size: usize,
    /// The table schema the file is read against.
    schema: SchemaRef,
    /// Default-featured session with `t` registered.
    context: datafusion::prelude::SessionContext,
}

impl HotTable {
    /// The warehouse key the fixture Parquet object is stored at.
    pub const OBJECT: &str = "t.parquet";
    /// The warehouse key the fixture Vortex object is stored at.
    pub const VORTEX_OBJECT: &str = "t.vortex";

    /// Stores Parquet `file` under a fresh warehouse root, scanned by `leaf`,
    /// and registers `t` with `schema`.
    ///
    /// # Panics
    /// Panics when the fixture cannot be stored or registered.
    pub fn new_parquet(file: &Bytes, schema: SchemaRef, leaf: ParquetHotLeaf) -> Self {
        let root = tempfile::tempdir().expect("hot table root");
        Self::stored(root, file, schema, HotFormat::Parquet(leaf))
    }

    /// Stores Vortex `file` under a fresh warehouse root, read through a
    /// store that logs every ranged read, and registers `t` with
    /// `schema`.
    ///
    /// # Panics
    /// Panics when the fixture cannot be stored or registered.
    pub fn new_vortex(file: &Bytes, schema: SchemaRef) -> Self {
        let root = tempfile::tempdir().expect("hot table root");
        let reads = Arc::default();
        let objects = logged_warehouse(root.path(), &reads);
        Self::stored(root, file, schema, HotFormat::Vortex { reads, objects })
    }

    /// Stores Vortex `file` in a logged in-memory object store, which coalesces
    /// ranges as a remote backend does, and registers `t` with `schema`.
    ///
    /// # Panics
    /// Panics when the fixture cannot be stored or registered.
    pub async fn new_vortex_remote(file: &Bytes, schema: SchemaRef) -> Self {
        use object_store::ObjectStoreExt as _;

        let root = tempfile::tempdir().expect("hot table root");
        let reads: Arc<ReadLog> = Arc::default();
        let store = LoggedStore {
            inner: Arc::new(object_store::memory::InMemory::new()),
            log: Arc::clone(&reads),
        };
        store
            .put(
                &object_store::path::Path::from(Self::VORTEX_OBJECT),
                file.clone().into(),
            )
            .await
            .expect("remote hot table object");
        let Ok(storage) = Arc::try_unwrap(BifrostStorage::for_test(root.path(), true)) else {
            panic!("a fresh fixture storage is unshared");
        };
        let objects = Arc::new(BifrostIcebergStorage::new(
            Arc::new(storage.with_objects_for_test(|_| Arc::new(store))),
            &format!("file://{}", root.path().display()),
        ));
        Self::stored(root, file, schema, HotFormat::Vortex { reads, objects })
    }

    /// The session `t` is registered in.
    pub fn context(&self) -> &datafusion::prelude::SessionContext {
        &self.context
    }

    /// The warehouse root holding the table's one object.
    pub fn root(&self) -> &std::path::Path {
        self.root.path()
    }

    /// The table's object size in bytes.
    pub const fn size(&self) -> usize {
        self.size
    }

    /// The table schema the object is read against.
    pub const fn schema(&self) -> &SchemaRef {
        &self.schema
    }

    /// The logged warehouse every Vortex scan of this table reads through.
    ///
    /// # Panics
    /// Panics when the table is a Parquet table.
    pub fn warehouse(&self) -> &Arc<crate::catalog::iceberg_storage::BifrostIcebergStorage> {
        match &self.format {
            HotFormat::Vortex { objects, .. } => objects,
            HotFormat::Parquet(_) => panic!("a Vortex table reads a warehouse"),
        }
    }

    /// The ranged reads of every Vortex scan of this table so far.
    ///
    /// # Panics
    /// Panics when the table is a Parquet table.
    pub fn reads(&self) -> &crate::vortex::tests::ReadLog {
        match &self.format {
            HotFormat::Vortex { reads, .. } => reads,
            HotFormat::Parquet(_) => panic!("a Vortex table logs its reads"),
        }
    }

    /// Deletes the table's Vortex object from the warehouse, as an
    /// expiry would after a query's cut was chosen.
    ///
    /// # Panics
    /// Panics when the table is a Parquet table or the object cannot be
    /// removed.
    pub fn remove_vortex_object(&self) {
        assert!(
            matches!(self.format, HotFormat::Vortex { .. }),
            "a Vortex table"
        );
        std::fs::remove_file(self.root.path().join(Self::VORTEX_OBJECT))
            .expect("remove the hot table object");
    }

    /// Stores `file` under `root` as the table's one object and registers `t`.
    ///
    /// # Panics
    /// Panics when the fixture cannot be stored or registered.
    fn stored(root: tempfile::TempDir, file: &Bytes, schema: SchemaRef, format: HotFormat) -> Self {
        let object = match format {
            HotFormat::Parquet(_) => Self::OBJECT,
            HotFormat::Vortex { .. } => Self::VORTEX_OBJECT,
        };
        std::fs::write(root.path().join(object), file).expect("hot table object");
        let context = datafusion::prelude::SessionContext::new();
        context
            .register_table(
                "t",
                Arc::new(
                    datafusion::datasource::MemTable::try_new(
                        Arc::clone(&schema),
                        vec![Vec::new()],
                    )
                    .expect("table"),
                ),
            )
            .expect("register");
        Self {
            root,
            format,
            size: file.len(),
            schema,
            context,
        }
    }

    /// Builds the production hot scan over the whole table.
    ///
    /// # Panics
    /// Panics when the scan does not plan.
    pub fn scan(&self, options: &ConfigOptions) -> Arc<dyn ExecutionPlan> {
        let objects = match &self.format {
            HotFormat::Parquet(leaf) => return leaf(self, options),
            HotFormat::Vortex { objects, .. } => HotObjects::Warehouse(Arc::clone(objects)),
        };
        crate::hot_files::hot_file_scan(
            crate::vortex_scan::vortex_source(&objects, *FIXTURE_TENANT, &self.schema),
            vec![HotFileSource {
                location: Self::VORTEX_OBJECT.to_owned(),
                size_bytes: self.size,
                row_count: None,
                event_time: crate::catalog::event_time::EventTimeStatistics::Unusable(
                    crate::catalog::event_time::EventTimeBoundsDefect::Missing,
                ),
            }],
            &objects,
            &self.schema,
            None,
            &Arc::new(options.clone()),
            None,
        )
        .expect("hot scan plans")
    }

    /// Plans `sql` over `t` with its scan swapped for the hot scan, its
    /// filters pushed into that scan by `DataFusion`'s `FilterPushdown`
    /// and the projections above merged into it by `ProjectionPushdown`,
    /// the order an Oracle session runs them in.
    ///
    /// Each call plans afresh: executing a plan leaves state behind (a
    /// `TopK`'s dynamic filter), so a reused plan would not start from what
    /// the rules see at planning.
    ///
    /// # Panics
    /// Panics when the query does not plan.
    pub async fn plan(&self, sql: &str) -> Arc<dyn ExecutionPlan> {
        self.plan_with(
            sql,
            &crate::resources::OracleSessionShape::for_test().config_options(),
        )
        .await
    }

    /// Plans `sql` as [`Self::plan`] does, under `options`.
    ///
    /// # Panics
    /// Panics when the query does not plan.
    async fn plan_with(&self, sql: &str, options: &ConfigOptions) -> Arc<dyn ExecutionPlan> {
        use datafusion::physical_optimizer::PhysicalOptimizerRule as _;

        let raw = self
            .context
            .sql(sql)
            .await
            .expect(sql)
            .create_physical_plan()
            .await
            .expect(sql);
        let swapped =
            swap_leaf_scans_with_projection_from(raw, &self.schema, || self.scan(options));
        let filtered = datafusion::physical_optimizer::filter_pushdown::FilterPushdown::new()
            .optimize(swapped, options)
            .expect("filter pushdown");
        datafusion::physical_optimizer::projection_pushdown::ProjectionPushdown::new()
            .optimize(filtered, options)
            .expect("projection pushdown")
    }

    /// Runs `plan` to completion on this table's session.
    ///
    /// # Panics
    /// Panics when execution fails.
    pub async fn run(&self, plan: Arc<dyn ExecutionPlan>) -> Vec<RecordBatch> {
        datafusion::physical_plan::collect(plan, self.context.task_ctx())
            .await
            .expect("hot rows")
    }

    /// Plans and runs `sql`, returning its rows as one batch.
    ///
    /// # Panics
    /// Panics when the query does not plan or execute.
    pub async fn sql(&self, sql: &str) -> RecordBatch {
        let plan = self.plan(sql).await;
        let schema = plan.schema();
        arrow::compute::concat_batches(&schema, &self.run(plan).await).expect("concat")
    }

    /// Runs `SELECT id FROM t WHERE {filter}` with the filter pushed into
    /// the hot scan and Parquet statistics pruning set to `pruning`,
    /// returning the `id` column in order.
    ///
    /// # Panics
    /// Panics when the query fails.
    pub async fn ids(&self, filter: &str, pruning: bool) -> Vec<i64> {
        let mut options = crate::resources::OracleSessionShape::for_test().config_options();
        options.execution.parquet.pruning = pruning;
        let plan = self
            .plan_with(
                &format!("SELECT id FROM t WHERE {filter} ORDER BY id"),
                &options,
            )
            .await;
        self.run(plan)
            .await
            .iter()
            .flat_map(|batch| {
                batch
                    .column_by_name("id")
                    .expect("id")
                    .as_primitive::<Int64Type>()
                    .values()
                    .to_vec()
            })
            .collect()
    }
}

/// Returns `batch`'s first column as `Int64` values.
///
/// # Panics
///
/// Panics if `batch` has no columns or its first column is not `Int64`.
pub fn int64s(batch: &RecordBatch) -> Vec<i64> {
    batch
        .column(0)
        .as_primitive::<Int64Type>()
        .values()
        .to_vec()
}

/// Returns `batch`'s columns as optional text, one vector per column.
///
/// # Panics
///
/// Panics if any column is not `Utf8`.
pub fn texts(batch: &RecordBatch) -> Vec<Vec<Option<String>>> {
    batch
        .columns()
        .iter()
        .map(|column| {
            column
                .as_string::<i32>()
                .iter()
                .map(|cell| cell.map(ToOwned::to_owned))
                .collect()
        })
        .collect()
}

/// Returns how many blocks Q11's `COUNT(DISTINCT)` pair kernel has folded so
/// far in this process: the proven non-null `PairRep` `4x6` identity when
/// `nullable` is `false`, the nullable `PairRepVal` `5x8` image when `true`.
///
/// Callers diff it around one fused execution to prove which kernel a
/// production-planned query selected.
#[must_use]
pub fn q11_pair_kernel_blocks(nullable: bool) -> usize {
    crate::engine::probe::q11_pair_kernel_blocks(nullable)
}

/// Q11's `MobilePhone`, `MobilePhoneModel`, and `UserID` columns over `rows`:
/// skewed phones and models, with a NULL every 11th phone, 13th model, and
/// 7th user when `nulls`.
pub fn q11_columns(nulls: bool, rows: std::ops::Range<i64>) -> Vec<ArrayRef> {
    use arrow::array::Int32Array;

    let models = ["", "iPhone", "Galaxy", "Pixel", "Galaxy S"];
    let null = |i: i64, m: i64| nulls && i % m == 0;
    let phone = |i: i64| i32::try_from(if i % 3 == 0 { 0 } else { i % 6 }).ok();
    let model = |i: i64| models[usize::try_from((i / 3) % 5).unwrap_or(0)].to_owned();
    vec![
        Arc::new(Int32Array::from_iter(
            rows.clone().map(|i| phone(i).filter(|_| !null(i, 11))),
        )),
        Arc::new(StringArray::from_iter(
            rows.clone().map(|i| (!null(i, 13)).then(|| model(i))),
        )),
        Arc::new(Int64Array::from_iter(
            rows.map(|i| (!null(i, 7)).then_some((i * 7_919) % 211 - 100)),
        )),
    ]
}

/// Builds a projection-fixture `RecordBatch` with explicit `duration_ms`
/// (nullable) and `event_time` values.
///
/// # Panics
///
/// Panics if `durations` and `times` have different lengths or fail Arrow
/// `RecordBatch` validation against `schema`.
pub fn exact_stats_batch(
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

/// Replaces every leaf scan in `plan` with a `ProjectionExec` over the scan
/// returned by `make_scan`, matching each leaf node's output schema against
/// `schema`.
///
/// # Panics
///
/// Panics if any projected column is missing from `schema` or tree rewrite
/// fails.
pub fn swap_leaf_scans_with_projection_from(
    plan: Arc<dyn ExecutionPlan>,
    schema: &SchemaRef,
    mut make_scan: impl FnMut() -> Arc<dyn ExecutionPlan>,
) -> Arc<dyn ExecutionPlan> {
    use datafusion::common::tree_node::{Transformed, TreeNode as _};

    plan.transform_up(|node| {
        if !node.children().is_empty() {
            return Ok(Transformed::no(node));
        }
        let cols = node
            .schema()
            .fields()
            .iter()
            .map(|field| {
                let idx = schema.index_of(field.name()).expect("scan column");
                ProjectionExpr::new(
                    Arc::new(datafusion::physical_expr::expressions::Column::new(
                        field.name(),
                        idx,
                    )),
                    field.name(),
                )
            })
            .collect::<Vec<_>>();
        Ok(Transformed::yes(Arc::new(
            datafusion::physical_plan::projection::ProjectionExec::try_new(cols, make_scan())?,
        )))
    })
    .expect("swap scan")
    .data
}

/// Replaces every leaf scan in `plan` with a `ProjectionExec` over shared
/// `base_scan`, matching each leaf node's output schema against `schema`.
///
/// # Panics
///
/// Panics if any projected column is missing from `schema` or tree rewrite
/// fails.
pub fn swap_leaf_scans_with_projection(
    plan: Arc<dyn ExecutionPlan>,
    schema: &SchemaRef,
    base_scan: &Arc<dyn ExecutionPlan>,
) -> Arc<dyn ExecutionPlan> {
    swap_leaf_scans_with_projection_from(plan, schema, || Arc::clone(base_scan))
}

/// Thin [`TableProvider`] serving persisted Vortex files through the
/// production `vortex_source_with_options` + `hot_file_scan` seam.
#[derive(Debug)]
pub struct HotVortexFilesTable {
    /// Table Arrow schema.
    pub schema: SchemaRef,
    /// Production warehouse owning the object store and `ImmutableFileCache`.
    pub warehouse: Arc<BifrostIcebergStorage>,
    /// Owning tenant identity for cache keying and seal validation.
    pub tenant: DataTenantId,
    /// Persisted `(location, size_bytes)` pairs backing this table.
    pub files: Vec<(String, usize)>,
    /// Optional event-time column name forwarded to [`hot_file_scan`].
    pub event_time_column: Option<&'static str>,
    /// Optional partition cap forwarded to [`hot_file_scan`].
    pub max_partitions: Option<usize>,
    /// Whether `supports_filters_pushdown` advertises `Inexact` instead of `Unsupported`.
    pub inexact_filter_pushdown: bool,
}

impl HotVortexFilesTable {
    /// Creates a [`TableProvider`] over persisted `(location, size_bytes)`
    /// Vortex files using `"wyrd_ingested_at"` as the event-time column,
    /// unbounded partitions, and cache writes enabled.
    #[must_use]
    pub fn new(
        schema: SchemaRef,
        warehouse: Arc<BifrostIcebergStorage>,
        tenant: DataTenantId,
        files: Vec<(String, usize)>,
    ) -> Self {
        Self {
            schema,
            warehouse,
            tenant,
            files,
            event_time_column: Some("wyrd_ingested_at"),
            max_partitions: None,
            inexact_filter_pushdown: false,
        }
    }

    /// Overrides the event-time column name forwarded to [`hot_file_scan`].
    #[must_use]
    pub const fn with_event_time_column(mut self, event_time_column: Option<&'static str>) -> Self {
        self.event_time_column = event_time_column;
        self
    }

    /// Overrides the optional partition cap forwarded to [`hot_file_scan`].
    #[must_use]
    pub const fn with_max_partitions(mut self, max_partitions: Option<usize>) -> Self {
        self.max_partitions = max_partitions;
        self
    }

    /// Enables advertising `TableProviderFilterPushDown::Inexact` for filters.
    #[must_use]
    pub const fn with_inexact_filter_pushdown(mut self, inexact_filter_pushdown: bool) -> Self {
        self.inexact_filter_pushdown = inexact_filter_pushdown;
        self
    }

    /// Builds the unprojected production hot-file scan over `self.files`.
    ///
    /// # Errors
    ///
    /// Returns any [`datafusion::error::DataFusionError`] raised by
    /// [`hot_file_scan`].
    pub fn unprojected_scan(&self) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        let objects = HotObjects::Warehouse(Arc::clone(&self.warehouse));
        let source = vortex_source_with_options(&objects, self.tenant, &self.schema, true, None);
        let hot_files = self
            .files
            .iter()
            .map(|(location, size_bytes)| HotFileSource {
                location: location.clone(),
                size_bytes: *size_bytes,
                row_count: None,
                event_time: EventTimeStatistics::Unusable(EventTimeBoundsDefect::Missing),
            })
            .collect();
        hot_file_scan(
            source,
            hot_files,
            &objects,
            &self.schema,
            self.event_time_column,
            &Arc::new(OracleSessionShape::for_test().config_options()),
            self.max_partitions,
        )
    }
}

#[async_trait::async_trait]
impl TableProvider for HotVortexFilesTable {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }

    fn table_type(&self) -> TableType {
        TableType::Base
    }

    /// Builds a physical scan plan over the persisted Vortex files, applying
    /// optional column projection.
    ///
    /// # Errors
    ///
    /// Returns any [`datafusion::error::DataFusionError`] raised by
    /// [`Self::unprojected_scan`] or `ProjectionExec::try_new`.
    async fn scan(
        &self,
        _state: &dyn Session,
        projection: Option<&[usize]>,
        _filters: &[Expr],
        _limit: Option<usize>,
    ) -> DataFusionResult<Arc<dyn ExecutionPlan>> {
        let plan = self.unprojected_scan()?;
        if let Some(indices) = projection {
            let exprs: Vec<(Arc<dyn datafusion::physical_expr::PhysicalExpr>, String)> = indices
                .iter()
                .map(|&idx| {
                    let field = self.schema.field(idx);
                    (
                        Arc::new(datafusion::physical_expr::expressions::Column::new(
                            field.name(),
                            idx,
                        ))
                            as Arc<dyn datafusion::physical_expr::PhysicalExpr>,
                        field.name().clone(),
                    )
                })
                .collect();
            return Ok(Arc::new(
                datafusion::physical_plan::projection::ProjectionExec::try_new(exprs, plan)?,
            ));
        }
        Ok(plan)
    }

    fn supports_filters_pushdown(
        &self,
        filters: &[&Expr],
    ) -> DataFusionResult<Vec<datafusion::logical_expr::TableProviderFilterPushDown>> {
        let mode = if self.inexact_filter_pushdown {
            datafusion::logical_expr::TableProviderFilterPushDown::Inexact
        } else {
            datafusion::logical_expr::TableProviderFilterPushDown::Unsupported
        };
        Ok(vec![mode; filters.len()])
    }
}

/// A file too large for the opening footer read: `rows` ids and names.
///
/// # Panics
///
/// Panics if the batch does not validate against its schema.
pub fn large_batch(rows: i64) -> arrow::array::RecordBatch {
    let id = |field: arrow::datatypes::Field, id: &str| {
        field.with_metadata(std::collections::HashMap::from([(
            crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
            id.to_owned(),
        )]))
    };
    arrow::array::RecordBatch::try_new(
        Arc::new(arrow::datatypes::Schema::new(vec![
            id(
                arrow::datatypes::Field::new("id", arrow::datatypes::DataType::Int64, false),
                "1",
            ),
            id(
                arrow::datatypes::Field::new("name", arrow::datatypes::DataType::Utf8, false),
                "2",
            ),
        ])),
        vec![
            Arc::new(arrow::array::Int64Array::from_iter_values(0..rows)),
            Arc::new(arrow::array::StringArray::from_iter_values((0..rows).map(
                |row| hex::encode(blake3::hash(&row.to_le_bytes()).as_bytes()),
            ))),
        ],
    )
    .expect("batch")
}
