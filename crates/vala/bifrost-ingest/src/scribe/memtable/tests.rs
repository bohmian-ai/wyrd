use super::*;

/// A pool that admits every reservation, for reads whose query memory a
/// test does not govern.
pub(crate) fn unbounded_pool() -> Arc<dyn datafusion::execution::memory_pool::MemoryPool> {
    Arc::new(datafusion::execution::memory_pool::UnboundedMemoryPool::default())
}
use crate::catalog::TableRef;

use crate::namespaces::BifrostNamespace;
use crate::scribe::wal::WalLsn;
use arrow::array::Int64Array;
use arrow::datatypes::{DataType, Field, Schema};

use std::sync::Arc;
use std::sync::Barrier;

fn make_test_batch(num_rows: usize) -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
    let array = Int64Array::from(vec![1i64; num_rows]);
    RecordBatch::try_new(schema, vec![Arc::new(array)]).expect("batch")
}

/// A required field resolves by field id across a rename, an added field
/// resolves to no column, and an id-less field selects by name unchanged.
///
/// # Panics
///
/// Panics when a field resolves to the wrong column or a duplicate is
/// accepted.
#[test]
fn projection_indices_resolve_by_field_id() {
    let with_id = |name: &str, id: &str| {
        Arc::new(
            Field::new(name, DataType::Utf8, true)
                .with_metadata([(PARQUET_FIELD_ID.to_owned(), id.to_owned())]),
        )
    };
    let captured: SchemaRef = Arc::new(Schema::new(vec![
        with_id("id", "1"),
        with_id("customer", "2"),
    ]));
    let required = [with_id("client", "2"), with_id("note", "3")];

    let projection = projection_indices(&captured, &required).expect("projection");

    assert_eq!(
        projection
            .iter()
            .map(|(field, index)| (field.name().as_str(), *index))
            .collect::<Vec<_>>(),
        [("client", Some(1)), ("note", None)]
    );
    let by_name = projection_indices(
        &captured,
        &[Arc::new(Field::new("id", DataType::Null, true))],
    )
    .expect("named projection");
    assert_eq!(by_name[0].0.data_type(), &DataType::Utf8);
    assert!(projection_indices(&captured, &[with_id("a", "2"), with_id("b", "2")]).is_err());
}

/// A learned generation serves covered Variant paths from its typed
/// leaves: a scalar projection, a filter-only count, null and mixed-type
/// paths, `IN`, nested and list paths, and repeated or reordered outputs
/// return the same values as the canonical generation of the same rows
/// without reconstructing a shredded column, while whole-root output
/// reconstructs the complete logical value.
///
/// Each read covers a learned and a canonical generation of identical
/// documents, so both batches must agree with the expected values, and
/// the learned batch's reconstruction count is observed directly.
///
/// # Panics
///
/// Panics when the fixture cannot learn or shred its layout, a read
/// fails, a value or schema differs, or a covered path reconstructs.
#[test]
fn covered_variant_paths_avoid_unrelated_reconstruction() {
    use arrow::array::Array as _;

    let documents = [
        Some(r#"{"region":"eu-west","nested":{"k":"a"},"tags":["x","y"]}"#),
        Some(r#"{"region":"us-east","nested":{"k":"b"},"tags":["z"]}"#),
        Some(r#"{"region":"eu-west","extra":true,"nested":{"k":"c"},"tags":[]}"#),
        Some(r#"{"nested":{},"tags":["w"]}"#),
        None,
        Some(r#"{"region":7,"nested":{"k":"d"},"tags":["v"]}"#),
    ];
    let rows = variant_document_rows(&documents);
    let logical = rows.schema();
    let (_memtable, capture, partitions) = learned_and_canonical_capture(&rows);
    let read = |filter: Option<&str>, outputs: &[(&str, &str)]| {
        read_generations(&capture, &partitions, &logical, filter, outputs)
    };

    let (batches, reconstructed) = read(None, &[("attrs ->> 'region'", "r")]);
    for batch in &batches {
        assert_eq!(batch.schema().field(0).name(), "r");
        assert_eq!(batch.schema().field(0).data_type(), &DataType::Utf8);
        assert_eq!(
            utf8_column(batch, 0),
            owned_texts(&[
                Some("eu-west"),
                Some("us-east"),
                Some("eu-west"),
                None,
                None,
                Some("7"),
            ])
        );
    }
    assert_eq!(reconstructed, 0, "a scalar path reads its leaf");

    let (batches, reconstructed) = read(Some("attrs ->> 'region' = 'eu-west'"), &[]);
    for batch in &batches {
        assert_eq!(batch.num_columns(), 0, "a filter-only input is not output");
        assert_eq!(batch.num_rows(), 2, "the count keeps its cardinality");
    }
    assert_eq!(reconstructed, 0, "a filter-only count reads its leaf");

    let (batches, reconstructed) = read(
        Some("attrs ->> 'region' IS NULL"),
        &[("value", "v"), ("attrs ->> 'region'", "r"), ("value", "v")],
    );
    for batch in &batches {
        let names = batch
            .schema()
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            ["v", "r", "v"],
            "outputs keep their order and repeats"
        );
        assert_eq!(int64_column(batch, 0), [3, 4]);
        assert_eq!(utf8_column(batch, 1), owned_texts(&[None, None]));
        assert_eq!(int64_column(batch, 2), [3, 4]);
    }
    assert_eq!(reconstructed, 0, "a null test reads its leaf");

    let (batches, reconstructed) = read(
        Some("attrs ->> 'region' IN ('us-east', '7')"),
        &[
            ("variant_get_text(attrs, 'nested', 'k')", "k"),
            ("variant_get_text(attrs, 'tags', 0)", "tag"),
        ],
    );
    for batch in &batches {
        assert_eq!(utf8_column(batch, 0), owned_texts(&[Some("b"), Some("d")]));
        assert_eq!(utf8_column(batch, 1), owned_texts(&[Some("z"), Some("v")]));
    }
    assert_eq!(reconstructed, 0, "nested, list, and IN paths read leaves");

    let (batches, reconstructed) = read(Some("attrs IS NOT NULL"), &[("attrs", "attrs")]);
    for batch in &batches {
        let attrs = batch.column(0);
        assert_eq!(
            attrs.data_type(),
            &wyrd_types::variant::variant_storage_type(),
            "a whole root is its complete logical value"
        );
        let json = parquet_variant_compute::variant_to_json(attrs).expect("Variant JSON");
        let parsed = json
            .iter()
            .map(|value| {
                serde_json::from_str::<serde_json::Value>(value.expect("non-null")).expect("JSON")
            })
            .collect::<Vec<_>>();
        let expected = documents
            .iter()
            .flatten()
            .map(|document| serde_json::from_str::<serde_json::Value>(document).expect("JSON"))
            .collect::<Vec<_>>();
        assert_eq!(parsed, expected, "residual fields survive");
    }
    assert_eq!(reconstructed, 1, "only the learned whole root reconstructs");
}

/// Plans `sql` as a physical expression over `schema`, the way a query
/// hands a live read its filter and outputs.
///
/// # Panics
///
/// Panics when `sql` does not parse or plan over `schema`.
fn plan_sql(schema: &SchemaRef, sql: &str) -> Arc<dyn datafusion::physical_expr::PhysicalExpr> {
    let context = datafusion::prelude::SessionContext::new();
    let df_schema =
        datafusion::common::DFSchema::try_from(Arc::clone(schema)).expect("logical schema");
    context
        .create_physical_expr(
            context
                .parse_sql_expr(sql, &df_schema)
                .expect("expression parses"),
            &df_schema,
        )
        .expect("expression plans")
}

/// Builds the read requirements of an optional SQL `filter` and each
/// `(expression, alias)` output, in order and with repeats kept.
///
/// # Panics
///
/// Panics when an expression does not plan over `schema`.
fn sql_requirements(
    schema: &SchemaRef,
    filter: Option<&str>,
    outputs: &[(&str, &str)],
) -> ReadRequirements {
    use datafusion::physical_expr::projection::{ProjectionExpr, ProjectionExprs};

    ReadRequirements {
        filter: filter.map(|sql| plan_sql(schema, sql)),
        outputs: ProjectionExprs::new(
            outputs
                .iter()
                .map(|(sql, alias)| ProjectionExpr::new(plan_sql(schema, sql), *alias)),
        ),
    }
}

/// Builds rows of an `Int64` `value` counting from zero beside a nullable
/// Variant `attrs` parsed from each JSON document.
///
/// # Panics
///
/// Panics when a document is not JSON or the Variant does not cast to
/// its stored shape.
fn variant_document_rows(documents: &[Option<&str>]) -> RecordBatch {
    let text: arrow::array::ArrayRef =
        Arc::new(arrow::array::StringArray::from(documents.to_vec()));
    let attrs: arrow::array::ArrayRef = parquet_variant_compute::json_to_variant(&text)
        .expect("valid JSON")
        .into();
    let attrs = arrow::compute::cast(&attrs, &wyrd_types::variant::variant_storage_type())
        .expect("Variant storage casts to the stored shape");
    let count = i64::try_from(documents.len()).expect("document count");
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("value", DataType::Int64, false),
            wyrd_types::variant::variant_field("attrs", true),
        ])),
        vec![Arc::new(Int64Array::from_iter_values(0..count)), attrs],
    )
    .expect("logical rows")
}

/// Captures `rows` twice from one memtable: once as a generation whose
/// learned layout shreds `attrs`, and once canonical on a later day.
///
/// Returns the memtable with the capture so the generations outlive
/// every read, and the partitions spanning both generations.
///
/// # Panics
///
/// Panics when the sample cannot learn a layout that shreds `attrs`, an
/// insert fails, or the capture cannot be taken.
fn learned_and_canonical_capture(
    rows: &RecordBatch,
) -> (
    Memtable,
    LiveCapture,
    std::ops::RangeInclusive<crate::catalog::layout::TimePartition>,
) {
    let logical = rows.schema();
    let learned_key = make_test_seal_key();
    let canonical_key = SealKey::new(
        learned_key.tenant,
        learned_key.table.clone(),
        crate::test_support::day_partition(2026, 7, 15),
    );
    let resources = crate::resources::ScribeResources::for_test();
    let mut sampler = iceberg::writer::file_writer::variant_shredding::VariantSampler::new(
        &logical,
        crate::parquet::writer_properties::BIFROST_VARIANT_SHREDDING,
        0,
        &[rows.num_rows()],
    );
    sampler
        .offer(rows, &vec![0; rows.num_rows()], 0)
        .expect("sample offer");
    let variant_layouts = crate::scribe::layout_cache::VariantLayoutCache::default();
    variant_layouts.install(
        &resources,
        (
            learned_key.tenant,
            learned_key.table.clone(),
            learned_key.table_version,
        ),
        Arc::clone(&logical),
        sampler.layout(),
    );
    let layout = variant_layouts
        .get(
            learned_key.tenant,
            &learned_key.table,
            learned_key.table_version,
        )
        .expect("the sample shreds `attrs`");
    let memtable = Memtable::new();
    memtable
        .insert_with_layout(
            &learned_key,
            make_test_meta(1),
            layout.shred(rows).expect("shredded rows"),
            Some(layout),
        )
        .expect("learned insert");
    memtable
        .insert(&canonical_key, make_test_meta(2), rows.clone())
        .expect("canonical insert");
    let capture = LiveCapture::take([&memtable], learned_key.tenant, &learned_key.table, None)
        .expect("locks")
        .expect("no registry to wait on");
    let partitions = learned_key.partition.time()..=canonical_key.partition.time();
    (memtable, capture, partitions)
}

/// Reads both generations of `capture` under a SQL `filter` and
/// `outputs`, returning each batch with the number of shredded columns
/// the read reconstructed.
///
/// # Panics
///
/// Panics when an expression does not plan, the read or its evaluation
/// fails, or the read does not return one batch per generation.
fn read_generations(
    capture: &LiveCapture,
    partitions: &std::ops::RangeInclusive<crate::catalog::layout::TimePartition>,
    logical: &SchemaRef,
    filter: Option<&str>,
    outputs: &[(&str, &str)],
) -> (Vec<RecordBatch>, usize) {
    let requirements = sql_requirements(logical, filter, outputs);
    let before = variant_reconstructions_for_test();
    let read = capture
        .read(
            partitions,
            logical.fields(),
            None,
            Some(&requirements),
            &unbounded_pool(),
        )
        .expect("capture read");
    let batches = read
        .evaluated()
        .expect("batches evaluate")
        .into_iter()
        .map(|readable| readable.batch)
        .collect::<Vec<_>>();
    assert_eq!(batches.len(), 2, "one batch per generation");
    (batches, variant_reconstructions_for_test() - before)
}

/// Returns the `Utf8` column at `column` as owned optional strings.
///
/// # Panics
///
/// Panics when the column is not `Utf8`.
fn utf8_column(batch: &RecordBatch, column: usize) -> Vec<Option<String>> {
    use arrow::array::AsArray as _;

    batch
        .column(column)
        .as_string::<i32>()
        .iter()
        .map(|value| value.map(str::to_owned))
        .collect()
}

/// Returns the `Int64` column at `column` as its values.
///
/// # Panics
///
/// Panics when the column is not `Int64`.
fn int64_column(batch: &RecordBatch, column: usize) -> Vec<i64> {
    use arrow::array::AsArray as _;

    batch
        .column(column)
        .as_primitive::<arrow::datatypes::Int64Type>()
        .values()
        .to_vec()
}

/// Returns `values` as owned optional strings, the shape
/// [`utf8_column`] reads.
fn owned_texts(values: &[Option<&str>]) -> Vec<Option<String>> {
    values
        .iter()
        .map(|value| value.map(str::to_owned))
        .collect()
}

/// A capture read prunes its memory batches by the query's predicate,
/// planned over the required fields, before projecting them: a batch
/// whose bounds exclude the key is never returned, the matching one is,
/// and every batch is kept without a predicate.
///
/// # Panics
///
/// Panics when the capture cannot be taken or read, the excluded batch is
/// kept, or the matching batch is dropped.
#[test]
fn capture_read_prunes_batches_before_projecting() {
    let memtable = Memtable::new();
    let key = make_test_seal_key();
    memtable
        .insert(&key, make_test_meta(1), make_test_batch(2))
        .expect("generation insert");
    memtable.freeze(&key).expect("frozen generation");
    let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
    let matching = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![Arc::new(Int64Array::from(vec![50_i64]))],
    )
    .expect("matching batch");
    memtable
        .insert(&key, make_test_meta(2), matching)
        .expect("active insert");
    let pruning = crate::scan_sizing::BatchPruning::try_new(
        &schema,
        Arc::new(datafusion::physical_expr::expressions::BinaryExpr::new(
            datafusion::physical_expr::expressions::col("id", &schema).expect("id column"),
            datafusion::logical_expr::Operator::Eq,
            datafusion::physical_expr::expressions::lit(50_i64),
        )),
    )
    .expect("pruning plans");
    let capture = LiveCapture::take([&memtable], key.tenant, &key.table, None)
        .expect("locks")
        .expect("no registry to wait on");
    let partitions = key.partition.time()..=key.partition.time();
    let lsns = |pruning| {
        let mut lsns = capture
            .read(
                &partitions,
                schema.fields(),
                pruning,
                None,
                &unbounded_pool(),
            )
            .expect("capture read")
            .evaluated()
            .expect("batches evaluate")
            .iter()
            .map(|batch| batch.wal_lsn_max.as_u64())
            .collect::<Vec<_>>();
        lsns.sort_unstable();
        lsns
    };

    assert_eq!(lsns(Some(&pruning)), vec![2]);
    assert_eq!(lsns(None), vec![1, 2]);
}

/// A capture read prunes on each batch's recorded bounds before building
/// projected bounds, so only the batch the predicate may match pays for
/// its projected statistics, and the read returns exactly that batch.
///
/// # Panics
///
/// Panics when the capture cannot be taken or read, the wrong batches are
/// returned, or projected bounds are built for a pruned batch.
#[test]
fn capture_read_projects_bounds_only_for_batches_recorded_bounds_keep() {
    let memtable = Memtable::new();
    let key = make_test_seal_key();
    let written = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("payload", DataType::Int64, false),
    ]));
    for (lsn, id) in [(1, 10_i64), (2, 50), (3, 90)] {
        let batch = RecordBatch::try_new(
            Arc::clone(&written),
            vec![
                Arc::new(Int64Array::from(vec![id])),
                Arc::new(Int64Array::from(vec![id])),
            ],
        )
        .expect("batch");
        memtable
            .insert(&key, make_test_meta(lsn), batch)
            .expect("insert");
    }
    let required = Arc::new(Schema::new(vec![written.field(0).clone()]));
    let pruning = crate::scan_sizing::BatchPruning::try_new(
        &required,
        Arc::new(datafusion::physical_expr::expressions::BinaryExpr::new(
            datafusion::physical_expr::expressions::col("id", &required).expect("id column"),
            datafusion::logical_expr::Operator::Eq,
            datafusion::physical_expr::expressions::lit(50_i64),
        )),
    )
    .expect("pruning plans");
    let capture = LiveCapture::take([&memtable], key.tenant, &key.table, None)
        .expect("locks")
        .expect("no registry to wait on");
    let partitions = key.partition.time()..=key.partition.time();
    PROJECTED_BOUNDS.with(|built| built.set(0));

    let batches = capture
        .read(
            &partitions,
            required.fields(),
            Some(&pruning),
            None,
            &unbounded_pool(),
        )
        .expect("capture read")
        .evaluated()
        .expect("batches evaluate");

    let lsns: Vec<u64> = batches
        .iter()
        .map(|batch| batch.wal_lsn_max.as_u64())
        .collect();
    assert_eq!(lsns, vec![2]);
    assert_eq!(PROJECTED_BOUNDS.with(std::cell::Cell::get), 1);
}

/// A batch storing its projected columns as the first batch did reuses
/// that batch's physical schema; one storing a column in another type
/// gets a schema of its own.
///
/// # Panics
///
/// Panics when the schema is rebuilt for a matching batch or reused for
/// a differing one.
#[test]
fn physical_projection_reuses_a_matching_schema_only() {
    let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, true)]));
    let projection = vec![(Arc::clone(schema.fields().first().expect("field")), Some(0))];
    let batch = |data_type: DataType| {
        let column =
            arrow::compute::cast(&Int64Array::from(vec![1_i64]), &data_type).expect("casts");
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new("stored", data_type, true)])),
            vec![column],
        )
        .expect("batch")
    };
    let first = physical_projection(&batch(DataType::Int64), &schema, &projection, None);
    let cached = first.schema();

    let same = physical_projection(&batch(DataType::Int64), &schema, &projection, Some(&cached));
    let other = physical_projection(&batch(DataType::Utf8), &schema, &projection, Some(&cached));

    assert!(Arc::ptr_eq(&same.schema(), &cached));
    assert!(!Arc::ptr_eq(&other.schema(), &cached));
    assert_eq!(other.schema().field(0).name(), "id");
    assert_eq!(other.schema().field(0).data_type(), &DataType::Utf8);
}

/// Appends of one source and run join, and evaluate together as one
/// batch holding every row in the order given, examining each row once;
/// an append of another generation joins none of them, evaluates alone,
/// and is refused in a group with them.
///
/// # Panics
///
/// Panics when the joins differ, the joined rows differ from the appends'
/// rows, a row is examined other than once, the lone batch does not
/// evaluate, or the mixed group evaluates.
#[test]
fn appends_of_one_run_evaluate_joined_as_one_batch() {
    use arrow::array::AsArray as _;

    let memtable = Memtable::new();
    let key = make_test_seal_key();
    let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
    let insert = |lsn: u64, ids: Vec<i64>| {
        let batch =
            RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(Int64Array::from(ids))])
                .expect("batch");
        memtable
            .insert(&key, make_test_meta(lsn), batch)
            .expect("insert");
    };
    insert(1, vec![0]);
    memtable.freeze(&key).expect("older generation");
    insert(2, vec![1, 2]);
    insert(3, vec![3]);
    insert(4, vec![4, 5]);
    let capture = LiveCapture::take([&memtable], key.tenant, &key.table, None)
        .expect("locks")
        .expect("no registry to wait on");
    let partitions = key.partition.time()..=key.partition.time();
    let read = capture
        .read(&partitions, schema.fields(), None, None, &unbounded_pool())
        .expect("capture read");
    let lsn = |batch: &LiveBatch| {
        batch
            .readable()
            .expect("evaluates")
            .expect("rows")
            .wal_lsn_max
            .as_u64()
    };
    let (older, current): (Vec<&LiveBatch>, Vec<&LiveBatch>) =
        read.batches.iter().partition(|batch| lsn(batch) == 1);
    let current: Vec<LiveBatch> = current.into_iter().cloned().collect();

    assert!(current.iter().all(|batch| current[0].joins(batch)));
    assert!(!current.iter().any(|batch| older[0].joins(batch)));
    let before = live_scan_for_test().0;
    let joined = LiveBatch::evaluate_joined(&current)
        .expect("evaluates")
        .expect("rows");
    assert_eq!(live_scan_for_test().0 - before, 5);
    assert_eq!(
        joined
            .column(0)
            .as_primitive::<arrow::datatypes::Int64Type>()
            .values(),
        &[1, 2, 3, 4, 5]
    );
    let alone = LiveBatch::evaluate_joined(&[older[0].clone()])
        .expect("a lone batch evaluates")
        .expect("rows");
    assert_eq!(alone.num_rows(), 1);
    assert!(LiveBatch::evaluate_joined(&[current[0].clone(), older[0].clone()]).is_err());
}

/// Identity bounds are each column's byte-ordered extremes, skipping
/// nulls, and unknown for a column holding no value or an over-long one.
///
/// # Panics
///
/// Panics when a bound differs from the expected extreme or is known
/// where it must be unknown.
#[test]
fn identity_bounds_skip_nulls_and_refuse_over_long_values() {
    let text = arrow::array::StringArray::from(vec![Some("t2"), None, Some("t1"), Some("t3")]);
    assert_eq!(
        identity_bounds(&text),
        Some((ScalarValue::from("t1"), ScalarValue::from("t3")))
    );
    let view = arrow::array::StringViewArray::from(vec!["b", "a"]);
    assert_eq!(
        identity_bounds(&view),
        Some((
            ScalarValue::Utf8View(Some("a".to_owned())),
            ScalarValue::Utf8View(Some("b".to_owned()))
        ))
    );
    let ids = arrow::array::FixedSizeBinaryArray::try_from_iter([[2_u8; 8], [1; 8]].into_iter())
        .expect("ids");
    assert_eq!(
        identity_bounds(&ids),
        Some((
            ScalarValue::FixedSizeBinary(8, Some(vec![1; 8])),
            ScalarValue::FixedSizeBinary(8, Some(vec![2; 8]))
        ))
    );
    let long = "m".repeat(IDENTITY_BOUND_BYTES + 1);
    let body = arrow::array::StringArray::from(vec!["a", long.as_str(), "z"]);
    assert_eq!(
        identity_bounds(&body),
        None,
        "an over-long value leaves the column unknown"
    );
    let empty = arrow::array::StringArray::from(vec![None::<&str>]);
    assert_eq!(
        identity_bounds(&empty),
        None,
        "an all-null column has no extremes"
    );
}

/// Catalog identity, time and child-match predicates prune memory
/// batches by their recorded bounds, and only where the bounds are known
/// to describe the column read.
///
/// Columns carry field ids, as catalog tables do. An older generation
/// predates `parent_id`, so its unknown bounds keep it
/// for a parent lookup. `IS NULL` keeps exactly the batch holding nulls.
/// Reading `id` cast to `Utf8View` adapts the column, so its bounds are
/// unknown and nothing is pruned.
///
/// # Panics
///
/// Panics when a batch that can match is pruned, or one that cannot is
/// kept where its bounds are known.
#[test]
fn identity_time_and_child_predicates_prune_only_by_known_bounds() {
    use datafusion::common::ScalarValue;
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::PhysicalExpr;
    use datafusion::physical_expr::expressions::{BinaryExpr, IsNullExpr, col, lit};

    let (_memtable, current, capture, partitions) = child_lookup_capture();
    let kept = |schema: &SchemaRef, predicate: Arc<dyn PhysicalExpr>| {
        let pruning =
            crate::scan_sizing::BatchPruning::try_new(schema, predicate).expect("pruning plans");
        let mut lsns = capture
            .read(
                &partitions,
                schema.fields(),
                Some(&pruning),
                None,
                &unbounded_pool(),
            )
            .expect("capture read")
            .evaluated()
            .expect("batches evaluate")
            .iter()
            .map(|batch| batch.wal_lsn_max.as_u64())
            .collect::<Vec<_>>();
        lsns.sort_unstable();
        lsns
    };
    let and = |left, right| -> Arc<dyn PhysicalExpr> {
        Arc::new(BinaryExpr::new(left, Operator::And, right))
    };
    let compare = |schema: &SchemaRef, name: &str, operator, value: ScalarValue| {
        Arc::new(BinaryExpr::new(
            col(name, schema).expect("column"),
            operator,
            lit(value),
        )) as Arc<dyn PhysicalExpr>
    };

    assert_eq!(
        kept(
            &current,
            and(
                compare(&current, "id", Operator::Eq, ScalarValue::from("m1")),
                compare(
                    &current,
                    "time",
                    Operator::GtEq,
                    ScalarValue::Int64(Some(15))
                ),
            ),
        ),
        vec![1, 3],
        "an id and time lookup keeps only the batches that can match"
    );
    assert_eq!(
        kept(
            &current,
            compare(
                &current,
                "parent_id",
                Operator::Eq,
                ScalarValue::FixedSizeBinary(8, Some(vec![1; 8])),
            ),
        ),
        vec![1, 2],
        "a child lookup keeps the match and the batch whose bounds are unknown"
    );
    assert_eq!(
        kept(
            &current,
            Arc::new(IsNullExpr::new(col("id", &current).expect("id column"))),
        ),
        vec![4],
        "IS NULL keeps exactly the batch holding a null id"
    );
    let adapted = Arc::new(Schema::new(vec![with_field_id(
        Field::new("id", DataType::Utf8View, true),
        "1",
    )]));
    assert_eq!(
        kept(
            &adapted,
            compare(
                &adapted,
                "id",
                Operator::Eq,
                ScalarValue::Utf8View(Some("m1".to_owned())),
            ),
        ),
        vec![1, 2, 3, 4],
        "a cast column's bounds are unknown, so nothing is pruned"
    );
}

/// Returns `field` carrying the Parquet field `id`, as catalog columns do.
fn with_field_id(field: Field, id: &str) -> Field {
    field.with_metadata([(PARQUET_FIELD_ID.to_owned(), id.to_owned())])
}

/// Captures one row per append over `id`, `time` and `parent_id` with
/// field ids 1 to 3: LSN 1 (`m1`, 40) in a frozen generation that
/// predates `parent_id`, then LSN 2 (`a1`, 10), LSN 3 (`m1`, 20) and
/// LSN 4 (null, 30) whose parent ids repeat bytes 1, 2 and 3.
///
/// Returns the memtable with the current schema, the capture, and its
/// one partition.
///
/// # Panics
///
/// Panics when a row cannot be built, inserted, or frozen, or the capture
/// cannot be taken.
fn child_lookup_capture() -> (
    Memtable,
    SchemaRef,
    LiveCapture,
    std::ops::RangeInclusive<crate::catalog::layout::TimePartition>,
) {
    let memtable = Memtable::new();
    let key = make_test_seal_key();
    let id = with_field_id(Field::new("id", DataType::Utf8, true), "1");
    let time = with_field_id(Field::new("time", DataType::Int64, false), "2");
    let parent = with_field_id(
        Field::new("parent_id", DataType::FixedSizeBinary(8), true),
        "3",
    );
    let older = Arc::new(Schema::new(vec![id.clone(), time.clone()]));
    let current = Arc::new(Schema::new(vec![id.clone(), time.clone(), parent.clone()]));
    let row = |lsn: u64, id: Option<&str>, at: i64, parent_id: Option<u8>| {
        let mut columns: Vec<arrow::array::ArrayRef> = vec![
            Arc::new(arrow::array::StringArray::from(vec![id])),
            Arc::new(Int64Array::from(vec![at])),
        ];
        let schema = match parent_id {
            Some(byte) => {
                columns.push(Arc::new(
                    arrow::array::FixedSizeBinaryArray::try_from_iter(std::iter::once([byte; 8]))
                        .expect("parent ids"),
                ));
                Arc::clone(&current)
            }
            None => Arc::clone(&older),
        };
        let batch = RecordBatch::try_new(schema, columns).expect("row batch");
        memtable
            .insert(&key, make_test_meta(lsn), batch)
            .expect("insert");
    };
    row(1, Some("m1"), 40, None);
    memtable.freeze(&key).expect("older generation");
    row(2, Some("a1"), 10, Some(1));
    row(3, Some("m1"), 20, Some(2));
    row(4, None, 30, Some(3));

    let partitions = key.partition.time()..=key.partition.time();
    let capture = LiveCapture::take([&memtable], key.tenant, &key.table, None)
        .expect("locks")
        .expect("no registry to wait on");
    (memtable, current, capture, partitions)
}

/// A live read counts the rows and decoded bytes of exactly the captured
/// batches it examines: a batch its bounds prune adds nothing, and a kept
/// batch adds its rows before any row filter and the recorded Arrow bytes
/// of the columns it reads.
///
/// # Panics
///
/// Panics when the capture cannot be read or the counted rows or bytes
/// differ from the examined batches'.
#[test]
fn capture_read_counts_the_rows_and_bytes_it_examines() {
    let memtable = Memtable::new();
    let key = make_test_seal_key();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("unread", DataType::Int64, false),
    ]));
    let batch = |ids: Vec<i64>| {
        let unread = Int64Array::from(vec![0_i64; ids.len()]);
        RecordBatch::try_new(
            Arc::clone(&schema),
            vec![Arc::new(Int64Array::from(ids)), Arc::new(unread)],
        )
        .expect("fixture batch")
    };
    memtable
        .insert(&key, make_test_meta(1), batch(vec![1, 2]))
        .expect("first insert");
    memtable
        .insert(&key, make_test_meta(2), batch(vec![50]))
        .expect("second insert");
    let required = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
    let pruning = crate::scan_sizing::BatchPruning::try_new(
        &required,
        Arc::new(datafusion::physical_expr::expressions::BinaryExpr::new(
            datafusion::physical_expr::expressions::col("id", &required).expect("id column"),
            datafusion::logical_expr::Operator::Eq,
            datafusion::physical_expr::expressions::lit(50_i64),
        )),
    )
    .expect("pruning plans");
    let capture = LiveCapture::take([&memtable], key.tenant, &key.table, None)
        .expect("locks")
        .expect("no registry to wait on");
    let partitions = key.partition.time()..=key.partition.time();
    let examined = |pruning| {
        let before = live_scan_for_test();
        capture
            .read(
                &partitions,
                required.fields(),
                pruning,
                None,
                &unbounded_pool(),
            )
            .expect("capture read")
            .evaluated()
            .expect("batches evaluate");
        let after = live_scan_for_test();
        (after.0 - before.0, after.1 - before.1)
    };

    assert_eq!(examined(Some(&pruning)), (1, 8), "only the kept batch");
    assert_eq!(examined(None), (3, 24), "every batch, `id` alone");
}

/// A capture shares a bucket's sealed runs and a generation's batches by
/// reference and copies only the bucket's unsealed tail; every read and
/// freeze keeps each append's rows paired with its WAL position, in order.
///
/// Each append's single `id` row equals its LSN, so a reordered or
/// misaligned batch is caught. The bucket is captured at exactly one full
/// run (no tail), then again after more appends span two sealed runs and
/// a tail; the earlier capture keeps its rows. Pruning keeps exactly the
/// batches whose bounds match across a run boundary, and freezing shares
/// one concatenated generation with all its bounds.
///
/// # Panics
///
/// Panics when a capture copies a sealed run or a frozen generation, or a
/// read, prune, or freeze loses, reorders, or misaligns an append.
#[test]
fn captures_share_sealed_runs_and_frozen_generations() {
    let memtable = Memtable::new();
    let key = make_test_seal_key();
    let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)]));
    let insert = |lsns: std::ops::RangeInclusive<u64>| {
        for lsn in lsns {
            let value = i64::try_from(lsn).expect("lsn value");
            let batch = RecordBatch::try_new(
                Arc::clone(&schema),
                vec![Arc::new(Int64Array::from(vec![value]))],
            )
            .expect("valued batch");
            memtable
                .insert(&key, make_test_meta(lsn), batch)
                .expect("active insert");
        }
    };
    let partitions = key.partition.time()..=key.partition.time();
    let lsns = |capture: &LiveCapture, pruning: Option<&crate::scan_sizing::BatchPruning>| {
        aligned_lsns(capture, &partitions, &schema, pruning)
    };
    let take = || {
        LiveCapture::take([&memtable], key.tenant, &key.table, None)
            .expect("locks")
            .expect("no registry to wait on")
    };
    let shares_sealed = |capture: &LiveCapture, sealed: usize| {
        let writable = memtable.writable.read().expect("writable lock");
        let bucket = &writable[&key];
        assert_eq!(bucket.runs.len(), sealed);
        for (captured, owned) in capture.memory[0].runs.iter().zip(&bucket.runs) {
            assert!(Arc::ptr_eq(&captured.batches, &owned.batches));
            assert!(Arc::ptr_eq(&captured.statistics, &owned.statistics));
            assert!(Arc::ptr_eq(&captured.wal_lsns, &owned.wal_lsns));
        }
    };
    let full = u64::try_from(APPEND_RUN_LEN).expect("run length");
    let total = 2 * full + 2;

    insert(1..=full);
    let exact = take();
    assert_eq!(exact.memory[0].runs.len(), 1, "a full run leaves no tail");
    shares_sealed(&exact, 1);
    assert_eq!(lsns(&exact, None), (1..=full).collect::<Vec<_>>());

    insert(full + 1..=total);
    let active = take();
    assert_eq!(
        active.memory[0].runs.len(),
        3,
        "two sealed runs and the tail"
    );
    shares_sealed(&active, 2);
    assert_eq!(active.memory[0].runs[2].batches.len(), 2);
    assert_eq!(lsns(&active, None), (1..=total).collect::<Vec<_>>());
    assert_eq!(
        lsns(&exact, None),
        (1..=full).collect::<Vec<_>>(),
        "an earlier capture keeps its rows"
    );

    let pruning = id_window_pruning(&schema, full - 2, full + 3);
    assert_eq!(
        lsns(&active, Some(&pruning)),
        (full - 2..=full + 3).collect::<Vec<_>>(),
        "pruning keeps exactly the matching batches across the run boundary"
    );

    let frozen = memtable.freeze(&key).expect("freeze");
    let appended = usize::try_from(total).expect("append count");
    assert_eq!(frozen.batches.len(), appended);
    assert_eq!(frozen.statistics.len(), appended);
    let captured = take();
    assert!(Arc::ptr_eq(
        &captured.memory[0].runs[0].batches,
        &frozen.batches
    ));
    assert_eq!(lsns(&captured, None), (1..=total).collect::<Vec<_>>());
    assert_eq!(
        lsns(&captured, Some(&pruning)),
        (full - 2..=full + 3).collect::<Vec<_>>()
    );
    assert_eq!(lsns(&active, None), (1..=total).collect::<Vec<_>>());
    assert_eq!(lsns(&exact, None), (1..=full).collect::<Vec<_>>());
}

/// Reads `capture` and returns each batch's WAL position, in read order,
/// after checking that the batch's one `id` row equals that position.
///
/// # Panics
///
/// Panics when the read or its evaluation fails, or a batch does not
/// hold exactly one `id` equal to its LSN.
fn aligned_lsns(
    capture: &LiveCapture,
    partitions: &std::ops::RangeInclusive<crate::catalog::layout::TimePartition>,
    schema: &SchemaRef,
    pruning: Option<&crate::scan_sizing::BatchPruning>,
) -> Vec<u64> {
    use arrow::array::Array as _;

    capture
        .read(
            partitions,
            schema.fields(),
            pruning,
            None,
            &unbounded_pool(),
        )
        .expect("capture read")
        .evaluated()
        .expect("batches evaluate")
        .iter()
        .map(|readable| {
            let lsn = readable.wal_lsn_max.as_u64();
            let ids = readable
                .batch
                .column(0)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("id column");
            assert_eq!(ids.len(), 1);
            assert_eq!(
                u64::try_from(ids.value(0)).ok(),
                Some(lsn),
                "rows follow their LSN"
            );
            lsn
        })
        .collect()
}

/// Plans batch pruning for `low <= id AND id <= high` over `schema`.
///
/// # Panics
///
/// Panics when a bound does not fit `i64` or the predicate does not plan.
fn id_window_pruning(schema: &SchemaRef, low: u64, high: u64) -> crate::scan_sizing::BatchPruning {
    use datafusion::logical_expr::Operator;
    use datafusion::physical_expr::expressions::{BinaryExpr, col, lit};

    let bound = |operator, value: u64| {
        Arc::new(BinaryExpr::new(
            col("id", schema).expect("id column"),
            operator,
            lit(i64::try_from(value).expect("bound value")),
        ))
    };
    crate::scan_sizing::BatchPruning::try_new(
        schema,
        Arc::new(BinaryExpr::new(
            bound(Operator::GtEq, low),
            Operator::And,
            bound(Operator::LtEq, high),
        )),
    )
    .expect("pruning plans")
}

/// A capture read that projects every written column, in order and
/// uncast, shares each batch's recorded bounds instead of copying them,
/// and a narrower projection copies only its columns' bounds. Either read
/// sizes its batch list exactly to the captured batches.
///
/// # Panics
///
/// Panics when the capture cannot be taken or read, or the whole read
/// does not share the recorded bounds.
#[test]
fn whole_schema_capture_read_shares_recorded_bounds() {
    let memtable = Memtable::new();
    let key = make_test_seal_key();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("other", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int64Array::from(vec![1_i64])),
            Arc::new(Int64Array::from(vec![2_i64])),
        ],
    )
    .expect("two-column batch");
    memtable
        .insert(&key, make_test_meta(1), batch)
        .expect("active insert");
    let capture = LiveCapture::take([&memtable], key.tenant, &key.table, None)
        .expect("locks")
        .expect("no registry to wait on");
    let partitions = key.partition.time()..=key.partition.time();
    let recorded = Arc::clone(&capture.memory[0].runs[0].statistics[0]);
    let read = |fields: &[FieldRef]| {
        let mut batches = capture
            .read(&partitions, fields, None, None, &unbounded_pool())
            .expect("capture read")
            .batches;
        assert_eq!(batches.capacity(), 1, "the batch list is sized once");
        batches.remove(0).statistics
    };

    assert!(Arc::ptr_eq(&read(schema.fields()), &recorded));
    let narrow = read(&schema.fields()[..1]);
    assert!(!Arc::ptr_eq(&narrow, &recorded));
    assert_eq!(narrow.column_statistics.len(), 1);
}

/// Buffers a live read computes for its query are reserved from the
/// querying session's core-backed pool as each batch is produced, and
/// nowhere else.
///
/// Over a Scribe-and-Oracle root, the Scribe follower's own execution
/// pool reserves exactly the allocations a computed `value + 1` output
/// does not share with its captured batches; the root attributes those
/// bytes to the Oracle holder alone, and the Scribe holder never moves. A
/// bare `value` output shares the captured buffers, so it reserves less
/// than one copy of them. Dropping the read returns every byte. Under a
/// ceiling that admits the first batch's output but not the second's,
/// opening succeeds, evaluating fails, and neither pool nor root keeps
/// anything once the read drops.
///
/// A partial `value % 2 = 0` filter copies each batch's survivors into a
/// workspace the read charges while it holds them: a zero-column count
/// returns exact row counts, peaks above one copy and keeps nothing; a
/// bare `value` output keeps the copies, peaks at exactly what it keeps,
/// so the handoff charges each allocation once; and a ceiling below one
/// copy refuses the count without residue.
///
/// # Panics
/// Panics when a fixture cannot be built, or a reservation, peak, the
/// root's attribution or a refusal differs from the above.
#[test]
fn computed_live_outputs_respect_query_memory_budget() {
    /// Rows in each captured batch.
    const ROWS: i64 = 1024;
    let (_memtable, schema, capture, partitions) = consecutive_value_capture(ROWS);
    let roles = scribe_and_oracle_roles();
    let scribe = roles.scribe().expect("Scribe capability");
    let held = || {
        let snapshot = scribe.memory_snapshot();
        (snapshot.oracle_total_bytes, snapshot.scribe_total_bytes)
    };
    let (_, scribe_before) = held();
    let read = |requirements: &ReadRequirements,
                pool: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>| {
        capture.read(&partitions, schema.fields(), None, Some(requirements), pool)
    };
    let requirements = |sql: &str| sql_requirements(&schema, None, &[(sql, "out")]);
    let column_bytes = 3 * usize::try_from(ROWS).expect("rows fit") * size_of::<i64>();
    let execution = scribe
        .follower_execution(crate::resources::ORACLE_PARTITION_MEMORY_BYTES)
        .expect("follower execution");
    let pool = execution.memory_pool();

    let computed = read(&requirements("value + 1"), pool).expect("a fitting computed read");
    let fresh = evaluated_unshared_bytes(&computed);
    assert!(fresh >= column_bytes, "the computed column is new memory");
    assert_eq!(pool.reserved(), fresh, "exactly the computed allocations");
    assert_eq!(held(), (fresh, scribe_before), "attributed to Oracle only");
    drop(computed);
    assert_eq!(pool.reserved(), 0, "dropping the read releases it");
    assert_eq!(held(), (0, scribe_before));

    let bare = read(&requirements("value"), pool).expect("a bare read");
    assert!(
        pool.reserved() < column_bytes,
        "shared captured buffers are not charged again"
    );
    assert_eq!(held(), (pool.reserved(), scribe_before));
    drop(bare);
    assert_eq!(held(), (0, scribe_before));

    let one_batch = fresh / 3;
    let tight = scribe
        .follower_execution(one_batch + one_batch / 2)
        .expect("follower execution");
    assert!(
        evaluation_refused(read(&requirements("value + 1"), tight.memory_pool())),
        "growth beyond the ceiling refuses the evaluation"
    );
    assert_eq!(tight.memory_pool().reserved(), 0, "no residue in the pool");
    assert_eq!(held(), (0, scribe_before), "no residue at the root");

    // An even-value filter keeps half of every batch, so evaluating it
    // copies the survivors into a batch the read holds while it derives
    // the outputs.
    let even = |outputs: &[(&str, &str)]| sql_requirements(&schema, Some("value % 2 = 0"), outputs);
    let survivors = usize::try_from(ROWS / 2).expect("rows fit") * size_of::<i64>();
    let count = PeakPool::over(pool);
    let counted = read(&even(&[]), &count.pool()).expect("a fitting filtered count");
    assert_eq!(
        counted
            .evaluated()
            .expect("batches evaluate")
            .iter()
            .map(|readable| (readable.batch.num_columns(), readable.batch.num_rows()))
            .collect::<Vec<_>>(),
        vec![(0, 512); 3],
        "exact surviving rows with no output columns"
    );
    assert!(
        count.peak() >= survivors,
        "the copied survivors are charged while held"
    );
    assert_eq!(pool.reserved(), 0, "a count retains no output buffers");
    drop(counted);
    assert_eq!(held(), (0, scribe_before));

    let kept = PeakPool::over(pool);
    let survived =
        read(&even(&[("value", "value")]), &kept.pool()).expect("a fitting filtered read");
    let retained = evaluated_unshared_bytes(&survived);
    assert!(retained >= 3 * survivors, "the survivors are copies");
    assert_eq!(pool.reserved(), retained, "each survivor once");
    assert_eq!(
        kept.peak(),
        retained,
        "workspace hands its survivors to the output without a double charge"
    );
    assert_eq!(held(), (retained, scribe_before));
    drop(survived);
    assert_eq!(held(), (0, scribe_before));

    let starved = scribe
        .follower_execution(survivors / 2)
        .expect("follower execution");
    assert!(
        evaluation_refused(read(&even(&[]), starved.memory_pool())),
        "filter workspace beyond the ceiling refuses the count"
    );
    assert_eq!(
        starved.memory_pool().reserved(),
        0,
        "no residue in the pool"
    );
    assert_eq!(held(), (0, scribe_before), "no residue at the root");
}

/// Captures three `value` batches of `rows` consecutive integers each,
/// counting from zero at LSNs 1 to 3, from one fresh memtable.
///
/// Returns the memtable with the schema, the capture, and its one
/// partition.
///
/// # Panics
///
/// Panics when a batch cannot be built or inserted, or the capture
/// cannot be taken.
fn consecutive_value_capture(
    rows: i64,
) -> (
    Memtable,
    SchemaRef,
    LiveCapture,
    std::ops::RangeInclusive<crate::catalog::layout::TimePartition>,
) {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        DataType::Int64,
        false,
    )]));
    let key = make_test_seal_key();
    let memtable = Memtable::new();
    for (lsn, start) in [(1, 0), (2, rows), (3, 2 * rows)] {
        memtable
            .insert(
                &key,
                make_test_meta(lsn),
                RecordBatch::try_new(
                    Arc::clone(&schema),
                    vec![Arc::new(Int64Array::from_iter_values(start..start + rows))],
                )
                .expect("rows"),
            )
            .expect("insert");
    }
    let capture = LiveCapture::take([&memtable], key.tenant, &key.table, None)
        .expect("locks")
        .expect("no registry to wait on");
    let partitions = key.partition.time()..=key.partition.time();
    (memtable, schema, capture, partitions)
}

/// Composes Scribe and Oracle over one shared memory root, so a test can
/// see which holder a follower read's reservations land on.
///
/// # Panics
///
/// Panics when the injected scratch observation overflows.
fn scribe_and_oracle_roles() -> crate::resources::BifrostRoleResources {
    crate::resources::BifrostRuntimeResources::composed_for_test(
        768 * 1024 * 1024,
        512 * 1024 * 1024,
        [
            crate::resources::BifrostRole::Scribe,
            crate::resources::BifrostRole::Oracle,
        ],
    )
}

/// Reports whether a read that opens without reserving anything refuses
/// to evaluate.
///
/// # Panics
///
/// Panics when opening the read fails.
fn evaluation_refused(read: Result<CapturedRead, ScribeError>) -> bool {
    read.expect("opening reserves nothing").evaluated().is_err()
}

/// Returns the distinct Arrow bytes an evaluated read's batches keep
/// alive.
///
/// # Panics
///
/// Panics when the read's batches do not evaluate.
fn evaluated_unshared_bytes(read: &CapturedRead) -> usize {
    crate::scribe::memory::unshared_arrow_bytes(
        &read
            .evaluated()
            .expect("batches evaluate")
            .iter()
            .map(|readable| readable.batch.clone())
            .collect::<Vec<_>>(),
        &[],
    )
}

/// A pass-through view of a real pool that records the most it held
/// after any growth, so a test can see a reservation released before the
/// read returns.
#[derive(Debug)]
struct PeakPool {
    /// The pool every call reaches.
    inner: Arc<dyn datafusion::execution::memory_pool::MemoryPool>,
    /// The largest `inner.reserved()` seen after a growth.
    peak: std::sync::atomic::AtomicUsize,
}

impl PeakPool {
    /// Wraps `inner`, which keeps owning every byte.
    fn over(inner: &Arc<dyn datafusion::execution::memory_pool::MemoryPool>) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::clone(inner),
            peak: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// This view as the pool a read reserves from.
    fn pool(self: &Arc<Self>) -> Arc<dyn datafusion::execution::memory_pool::MemoryPool> {
        Arc::clone(self) as _
    }

    /// The largest reservation `inner` held after any growth.
    fn peak(&self) -> usize {
        self.peak.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Records `inner`'s current reservation if it is the largest yet.
    fn record(&self) {
        self.peak
            .fetch_max(self.inner.reserved(), std::sync::atomic::Ordering::Relaxed);
    }
}

impl std::fmt::Display for PeakPool {
    /// Names the view after the pool it wraps.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "peak({})", self.inner)
    }
}

impl datafusion::execution::memory_pool::MemoryPool for PeakPool {
    /// Names this view.
    fn name(&self) -> &'static str {
        "peak"
    }

    /// Registers `consumer` with the wrapped pool.
    fn register(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
        self.inner.register(consumer);
    }

    /// Unregisters `consumer` from the wrapped pool.
    fn unregister(&self, consumer: &datafusion::execution::memory_pool::MemoryConsumer) {
        self.inner.unregister(consumer);
    }

    /// Grows the wrapped pool, then records the peak.
    fn grow(
        &self,
        reservation: &datafusion::execution::memory_pool::MemoryReservation,
        additional: usize,
    ) {
        self.inner.grow(reservation, additional);
        self.record();
    }

    /// Shrinks the wrapped pool.
    fn shrink(
        &self,
        reservation: &datafusion::execution::memory_pool::MemoryReservation,
        shrink: usize,
    ) {
        self.inner.shrink(reservation, shrink);
    }

    /// Tries to grow the wrapped pool, recording the peak on success.
    ///
    /// # Errors
    ///
    /// Returns the wrapped pool's refusal unchanged.
    fn try_grow(
        &self,
        reservation: &datafusion::execution::memory_pool::MemoryReservation,
        additional: usize,
    ) -> datafusion::error::Result<()> {
        self.inner.try_grow(reservation, additional)?;
        self.record();
        Ok(())
    }

    /// The wrapped pool's reservation.
    fn reserved(&self) -> usize {
        self.inner.reserved()
    }

    /// The wrapped pool's limit.
    fn memory_limit(&self) -> datafusion::execution::memory_pool::MemoryLimit {
        self.inner.memory_limit()
    }
}

fn make_test_meta(lsn: u64) -> ScribeAppendMeta {
    ScribeAppendMeta {
        batch_id: [0u8; 16],
        schema_fingerprint: [0; 32],
        data_digest: [0; 16],
        data_len: 0,
        payload_digest: [0; 16],
        payload_len: 0,
        slice_index: 0,
        slice_count: 1,
        rows_accepted: 100,
        wal_lsn_min: WalLsn::new(lsn),
        wal_lsn_max: WalLsn::new(lsn),
        seal_key: "test".to_string(),
    }
}

fn make_test_seal_key() -> SealKey {
    SealKey::new(
        crate::test_support::tenant(),
        TableRef::new(BifrostNamespace::Bifrost, "events"),
        crate::test_support::day_partition(2026, 7, 14),
    )
}

/// A provider cut suppresses exactly the generations a durable member serves.
///
/// Publication is a fact about a generation, not about a WAL interval. WAL
/// records are numbered from one node-global counter while generations are
/// sealed per tenant, table, partition, and shard, so a published member's
/// bounds routinely enclose positions a still-live generation owns. The cut
/// therefore excludes a generation only once something durable is already
/// serving its rows, and an enclosed live generation stays readable.
///
/// # Panics
///
/// Panics when a live generation is dropped or a durable one is served
/// twice.
#[test]
fn a_provider_cut_suppresses_only_generations_a_durable_member_serves() {
    let memtable = Memtable::new();
    let key = make_test_seal_key();
    for lsn in [1_u64, 30] {
        memtable
            .insert(&key, make_test_meta(lsn), make_test_batch(1))
            .expect("enclosing generation insert");
    }
    let enclosing = memtable.freeze(&key).expect("enclosing generation");
    for lsn in [12_u64, 20] {
        memtable
            .insert(&key, make_test_meta(lsn), make_test_batch(1))
            .expect("enclosed generation insert");
    }
    memtable.freeze(&key).expect("enclosed generation");
    memtable
        .insert(&key, make_test_meta(31), make_test_batch(1))
        .expect("active insert");
    let cut = |memtable: &Memtable| {
        memtable
            .readable_batches_for_range(
                key.tenant,
                &key.table,
                key.partition.time(),
                key.partition.time(),
                &[],
            )
            .expect("provider cut")
            .iter()
            .map(|batch| batch.wal_lsn_max.as_u64())
            .collect::<std::collections::BTreeSet<_>>()
    };

    assert_eq!(
        cut(&memtable),
        [1_u64, 12, 20, 30, 31].into_iter().collect(),
        "nothing durable serves these rows yet, so every one of them is live"
    );

    memtable
        .complete_staged(enclosing.seal_id, staged_member(1))
        .expect("the enclosing generation is staged");

    assert_eq!(
        cut(&memtable),
        [12_u64, 20, 31].into_iter().collect(),
        "the enclosed generation owns its own rows and the enclosing member's \
         bounds are not evidence about them"
    );
}

/// Builds one staged-member identity standing for a published shard run.
fn staged_member(generation: u64) -> crate::scribe::assembly::StagedMemberId {
    crate::scribe::assembly::StagedMemberId::new(0, generation)
}

#[test]
fn test_freeze_promotes_to_immutable_not_drop() {
    let memtable = Memtable::new();
    let seal_key = make_test_seal_key();
    memtable
        .insert(&seal_key, make_test_meta(10), make_test_batch(2))
        .expect("insert");

    let frozen = memtable.freeze(&seal_key).expect("freeze");

    assert_eq!(frozen.row_count(), 2);
    assert_eq!(memtable.row_count(&seal_key).expect("row count"), 0);
    assert_eq!(memtable.immutable_generation_count().expect("immutable"), 1);
    assert_eq!(memtable.pending_generation_count().expect("pending"), 1);
    assert_eq!(
        memtable
            .readable_batches(crate::test_support::tenant(), &seal_key.table)
            .expect("readable")
            .len(),
        1
    );
}

#[test]
fn retained_batch_lookup_covers_active_and_immutable_state() {
    let memtable = Memtable::new();
    let seal_key = make_test_seal_key();
    let batch_id = [7u8; 16];
    let mut meta = make_test_meta(10);
    meta.batch_id = batch_id;
    let identity = crate::scribe::wal::ScribeAppendPayloadIdentity {
        batch_id,
        schema_fingerprint: meta.schema_fingerprint,
        data_digest: meta.data_digest,
        data_len: meta.data_len,
        slice_index: meta.slice_index,
        slice_count: meta.slice_count,
    };
    memtable
        .insert(&seal_key, meta, make_test_batch(2))
        .expect("insert");
    assert_eq!(
        memtable
            .retained_batch_rows(&seal_key, identity,)
            .expect("active lookup"),
        Some(100)
    );
    memtable.freeze(&seal_key).expect("freeze");
    assert_eq!(
        memtable
            .retained_batch_rows(&seal_key, identity,)
            .expect("immutable lookup"),
        Some(100)
    );
    assert_eq!(
        memtable
            .retained_batch_rows(
                &seal_key,
                crate::scribe::wal::ScribeAppendPayloadIdentity {
                    batch_id: [8u8; 16],
                    schema_fingerprint: [0; 32],
                    data_digest: [0; 16],
                    data_len: 0,
                    slice_index: 0,
                    slice_count: 1,
                },
            )
            .expect("missing lookup"),
        None
    );
}

/// One seal key retains several frozen generations, and only the ones that
/// have not yet been staged are served from memory.
///
/// The two clauses belong together: freezing must not collapse generations
/// into one another, and a generation that reached its staged member must
/// stop being served here, because from that point the staged source is its
/// single authority and serving both would double its rows.
#[test]
fn test_multiple_frozen_generations_same_seal_key() {
    let memtable = Memtable::new();
    let seal_key = make_test_seal_key();
    memtable
        .insert(&seal_key, make_test_meta(10), make_test_batch(1))
        .expect("first insert");
    let first = memtable.freeze(&seal_key).expect("first freeze");
    memtable
        .complete_staged(first.seal_id, staged_member(10))
        .expect("first complete");

    memtable
        .insert(&seal_key, make_test_meta(20), make_test_batch(1))
        .expect("second insert");
    let second = memtable.freeze(&seal_key).expect("second freeze");

    assert_ne!(first.seal_id, second.seal_id);
    assert_eq!(memtable.immutable_generation_count().expect("immutable"), 2);
    let lsns: Vec<_> = memtable
        .readable_batches(crate::test_support::tenant(), &seal_key.table)
        .expect("readable")
        .into_iter()
        .map(|batch| batch.wal_lsn_max)
        .collect();
    assert_eq!(
        lsns,
        vec![WalLsn::new(20)],
        "a staged generation is served by its staged member, not by the retained Arrow copy"
    );
}

/// Verifies that a committed generation retires on the first sweep after commit,
/// and that its empty bucket is also removed.
///
/// Retirement is immediate: `Committed` implies durably published parquet,
/// so no grace period is required before the accounting releases.
#[test]
fn committed_generation_retires_at_first_sweep() {
    let memtable = Memtable::new();
    let seal_key = make_test_seal_key();
    memtable
        .insert(&seal_key, make_test_meta(10), make_test_batch(1))
        .expect("insert");
    let frozen = memtable.freeze(&seal_key).expect("freeze");
    memtable
        .complete_staged(frozen.seal_id, staged_member(10))
        .expect("complete");

    assert_eq!(
        memtable.sweep_once().expect("first sweep").len(),
        1,
        "committed generation retires at the first sweep"
    );
    assert_eq!(memtable.immutable_generation_count().expect("immutable"), 0);
    assert_eq!(
        memtable.stats().expect("retired stats").immutable_buckets,
        0
    );
}

/// Verifies that a frozen generation in `PendingCommit` state never retires,
/// even when a sweep runs. Retirement is gated on `Committed`, which requires
/// the SQL transaction to have committed durably.
#[test]
fn pending_generations_never_retire() {
    let memtable = Memtable::new();
    let seal_key = make_test_seal_key();
    memtable
        .insert(&seal_key, make_test_meta(10), make_test_batch(1))
        .expect("insert");
    memtable.freeze(&seal_key).expect("freeze");
    assert!(
        memtable.sweep_once().expect("sweep").is_empty(),
        "PendingCommit generation must not retire before SQL commit"
    );
    assert_eq!(memtable.immutable_generation_count().expect("immutable"), 1);
}

#[test]
fn row_count_does_not_trigger_generation_rotation() {
    let memtable = Memtable::new();
    let seal_key = make_test_seal_key();

    // Insert 60k rows in 6 batches of 10k each
    for i in 0..6 {
        let batch = make_test_batch(10_000);
        memtable
            .insert(&seal_key, make_test_meta(i), batch)
            .expect("insert");
    }

    assert!(!memtable.should_seal(&seal_key).expect("should_seal"));
    assert_eq!(memtable.row_count(&seal_key).expect("row_count"), 60_000);
}

/// Proves only a non-empty bucket crossing the target requests a pre-insert seal.
#[test]
fn would_cross_rotation_bounds_generation() {
    let incoming = make_test_batch(2);
    let incoming_bytes = estimate_batch_bytes(&incoming);
    let memtable = Memtable::new_with_rotation(incoming_bytes + 1);
    let seal_key = make_test_seal_key();

    assert!(
        !memtable
            .would_cross_rotation(&seal_key, &make_test_batch(100))
            .expect("absent bucket")
    );
    memtable
        .insert(&seal_key, make_test_meta(1), make_test_batch(1))
        .expect("seed bucket");
    {
        let mut buckets = memtable.writable.write().expect("writable lock");
        buckets
            .get_mut(&seal_key)
            .expect("seed bucket")
            .bytes_accumulated = memtable.rotation_bytes - 1;
    }
    assert!(
        memtable
            .would_cross_rotation(&seal_key, &incoming)
            .expect("crossing bucket")
    );

    let empty_key = SealKey::new(
        seal_key.tenant,
        seal_key.table.clone(),
        crate::test_support::day_partition(2026, 7, 16),
    );
    memtable.writable.write().expect("writable lock").insert(
        empty_key.clone(),
        MemtableBucket::new(empty_key.clone(), incoming.schema()),
    );
    assert!(
        !memtable
            .would_cross_rotation(&empty_key, &make_test_batch(100))
            .expect("empty oversized bucket")
    );
}

/// Test-only retirement reports only bytes from generations it removed.
///
/// A `PendingCommit` generation is ineligible and is excluded from the sweep.
/// Only the `Committed` generation's bytes are returned and released.
#[test]
fn retirement_bytes_exclude_pending_commit_generations() {
    let memtable = Memtable::new();
    let seal_key = make_test_seal_key();

    // First generation: committed and immediately retirement-eligible.
    memtable
        .insert(&seal_key, make_test_meta(10), make_test_batch(1))
        .expect("first insert");
    let first = memtable.freeze(&seal_key).expect("first freeze");
    memtable
        .complete_staged(first.seal_id, staged_member(10))
        .expect("first complete");
    let first_bytes = memtable.stats().expect("first stats").immutable_bytes;

    // Second generation: still in PendingCommit — must not be retired.
    memtable
        .insert(&seal_key, make_test_meta(20), make_test_batch(1))
        .expect("second insert");
    memtable.freeze(&seal_key).expect("second freeze");
    let total_bytes = memtable.stats().expect("combined stats").immutable_bytes;

    let retired_bytes = memtable.sweep_once_for_test().expect("test retirement");
    assert_eq!(
        retired_bytes, first_bytes,
        "only the committed generation retires"
    );
    assert!(
        retired_bytes < total_bytes,
        "pending generation bytes excluded"
    );
    assert_eq!(
        memtable.stats().expect("remaining stats").immutable_bytes,
        total_bytes.saturating_sub(retired_bytes)
    );
    assert_eq!(
        memtable.immutable_generation_count().expect("remaining"),
        1,
        "pending generation remains"
    );
}

#[test]
fn historical_128_mib_predicate_is_removed() {
    let memtable = Memtable::new();
    let seal_key = make_test_seal_key();

    memtable
        .insert(&seal_key, make_test_meta(0), make_test_batch(1))
        .expect("insert");

    assert!(!memtable.should_seal(&seal_key).expect("should_seal"));
}

#[test]
fn inactivity_does_not_trigger_generation_rotation() {
    let memtable = Memtable::new();
    let seal_key = make_test_seal_key();

    let batch = make_test_batch(1);
    memtable
        .insert(&seal_key, make_test_meta(0), batch)
        .expect("insert");

    assert!(!memtable.should_seal(&seal_key).expect("should_seal"));
}

#[test]
fn pressure_selection_prefers_largest_then_oldest_writable_buckets() {
    let memtable = Memtable::new();
    let first = make_test_seal_key();
    let second = SealKey::new(
        first.tenant,
        first.table.clone(),
        crate::test_support::day_partition(2026, 7, 15),
    );
    memtable
        .insert(&first, make_test_meta(1), make_test_batch(1))
        .expect("first insert");
    memtable
        .insert(&second, make_test_meta(2), make_test_batch(1))
        .expect("second insert");
    {
        let mut buckets = memtable.writable.write().expect("writable lock");
        buckets
            .get_mut(&first)
            .expect("first bucket")
            .bytes_accumulated = 200;
        buckets
            .get_mut(&second)
            .expect("second bucket")
            .bytes_accumulated = 100;
    }
    let selected = Memtable::select_pressure_victims(
        memtable.pressure_candidates().expect("pressure candidates"),
        150,
    );
    assert_eq!(selected, vec![first]);
}

/// Victim selection depends only on the aggregated candidate set, never on
/// how a seal-key's buckets were partitioned across shards.
///
/// A shard-count change can leave one seal-key's buckets on several
/// shards after replay, and the pressure path
/// flattens every shard's `pressure_candidates` before selecting. Whether
/// the same three buckets arrive as one list or split across four shard
/// sub-lists (one empty), the flattened selection is identical.
#[test]
fn pressure_selection_is_shard_count_invariant() {
    let base = make_test_seal_key();
    let candidate = |day: u32, bytes: usize| PressureCandidate {
        seal_key: SealKey::new(
            base.tenant,
            base.table.clone(),
            crate::test_support::day_partition(2026, 7, day),
        ),
        writable_bytes: bytes,
        first_insert_at: Instant::now(),
        oldest_wal_lsn: None,
    };
    let a = candidate(10, 300);
    let b = candidate(11, 200);
    let c = candidate(12, 100);
    let to_release = 450;

    let one_shard = vec![a.clone(), b.clone(), c.clone()];
    let four_shards: Vec<PressureCandidate> = vec![
        vec![a.clone()],
        Vec::new(),
        vec![b.clone(), c.clone()],
        Vec::new(),
    ]
    .into_iter()
    .flatten()
    .collect();

    assert_eq!(
        Memtable::select_pressure_victims(one_shard, to_release),
        Memtable::select_pressure_victims(four_shards, to_release),
    );
}

/// The configured `seal_max_age` threads through `should_seal` so the age
/// trigger fires on the runtime value rather than the 10-minute constant.
///
/// A zero max-age makes the active generation immediately age-expired, so a
/// freshly inserted (sub-rotation) bucket seals at once — proving the value
/// passed to [`Memtable::new_with_config`] reaches the age predicate.
#[test]
fn configured_seal_max_age_threads_into_age_trigger() {
    let memtable = Memtable::new_with_config(1_000_000, Duration::from_secs(0));
    let key = make_test_seal_key();
    memtable
        .insert(&key, make_test_meta(1), make_test_batch(1))
        .expect("insert");
    assert!(memtable.should_seal(&key).expect("should_seal"));
}

/// Every seal cause preserves a nonzero lane.
///
/// # Panics
///
/// Panics when size, age, or pressure rewrites the bound shard identity or
/// registers a different hot-source ordinal.
#[test]
fn nonzero_shard_survives_size_age_and_pressure() {
    const SHARD: usize = 7;
    let exercise = |rotation_bytes: usize, max_age: Duration| {
        let registry = Arc::new(crate::scribe::hot_source::ScribeHotSourceRegistry::new());
        let memtable = Memtable::new_with_config(rotation_bytes, max_age)
            .with_hot_sources(SHARD, Arc::clone(&registry));
        (registry, memtable)
    };
    let key = make_test_seal_key();

    let (size_registry, size) = exercise(1, Duration::from_mins(1));
    size.insert(&key, make_test_meta(1), make_test_batch(1))
        .expect("size member inserts");
    assert!(size.should_seal(&key).expect("size predicate"));
    let size_frozen = size.freeze(&key).expect("size member freezes");
    assert_eq!(size_frozen.shard_id, SHARD);
    assert!(
        size_registry
            .authority(
                &key,
                crate::scribe::hot_source::GenerationOrdinal::new(
                    u16::try_from(SHARD).expect("fixture shard fits"),
                    size_frozen.seal_id,
                ),
            )
            .expect("size authority")
            .is_some()
    );

    let (_, age) = exercise(usize::MAX, Duration::ZERO);
    age.insert(&key, make_test_meta(2), make_test_batch(1))
        .expect("age member inserts");
    assert!(age.should_seal(&key).expect("age predicate"));
    assert_eq!(
        age.freeze(&key).expect("age member freezes").shard_id,
        SHARD
    );

    let (_, pressure) = exercise(usize::MAX, Duration::from_mins(1));
    pressure
        .insert(&key, make_test_meta(3), make_test_batch(1))
        .expect("pressure member inserts");
    let victim = Memtable::select_pressure_victims(
        pressure.pressure_candidates().expect("pressure candidates"),
        1,
    )
    .pop()
    .expect("one pressure victim");
    assert_eq!(
        pressure
            .freeze(&victim)
            .expect("pressure member freezes")
            .shard_id,
        SHARD
    );
}

/// Two revisions of one partition can hold the same generation ordinal:
/// recovery restores an old revision's staged member without advancing a
/// fresh lane's counter, and the new revision's first freeze reuses the
/// ordinal. Capture keys sources by their complete seal key, so both are
/// selected once, and publishing one suppresses only its own memory copy.
///
/// # Panics
///
/// Panics when the freeze does not reuse the ordinal, a capture omits or
/// duplicates either source, or publication suppresses the other key.
#[test]
fn revisions_sharing_an_ordinal_are_captured_by_full_key() {
    use crate::scribe::hot_source::{
        GenerationOrdinal, HotAuthority, RunFooters, ScribeHotSourceRegistry,
    };

    let registry = Arc::new(ScribeHotSourceRegistry::new());
    let old = make_test_seal_key();
    let new = old
        .clone()
        .with_table_version(old.table_version.next().expect("a next version"));
    let ordinal = GenerationOrdinal::new(0, 1);
    registry
        .restore_durable(
            &old,
            ordinal,
            HotAuthority::StagedRun {
                member: crate::scribe::assembly::StagedMemberId::new(0, 1),
                runs: vec![std::path::PathBuf::from("/stage/old-run.parquet")],
                bytes: 1_024,
                footers: RunFooters::default(),
                wal: (WalLsn::new(1), WalLsn::new(9)),
            },
        )
        .expect("the old revision's staged member restores");
    let memtable = Memtable::new_with_config(usize::MAX, Duration::from_mins(1))
        .with_hot_sources(0, Arc::clone(&registry));
    memtable
        .insert(&new, make_test_meta(10), make_test_batch(3))
        .expect("the new revision inserts");
    let frozen = memtable.freeze(&new).expect("the new revision freezes");
    assert_eq!(
        GenerationOrdinal::new(0, frozen.seal_id),
        ordinal,
        "the fresh lane reuses the restored ordinal"
    );

    let selected = |capture: &LiveCapture| {
        let memory: Vec<_> = capture
            .memory
            .iter()
            .map(|source| (source.seal_key.clone(), source.batch_count()))
            .collect();
        let staged: Vec<_> = capture
            .staged
            .as_ref()
            .expect("a registry capture")
            .sources()
            .iter()
            .map(|source| (source.key.clone(), source.generation))
            .collect();
        (memory, staged)
    };
    let capture = LiveCapture::take([&memtable], new.tenant, &new.table, Some(&registry))
        .expect("locks")
        .expect("no publication is unsettled");
    assert_eq!(
        selected(&capture),
        (vec![(new.clone(), 1)], vec![(old.clone(), ordinal)]),
        "the new memory rows and the old staged run are each selected once"
    );
    drop(capture);

    registry
        .begin_publication(&new, &[ordinal])
        .expect("the new generation's publication is marked");
    registry
        .advance(
            &new,
            ordinal,
            HotAuthority::Published {
                object_keys: vec!["objects/new.parquet".to_owned()],
            },
        )
        .expect("the new generation publishes");
    let capture = LiveCapture::take([&memtable], new.tenant, &new.table, Some(&registry))
        .expect("locks")
        .expect("the publication settled");
    assert_eq!(
        selected(&capture),
        (Vec::new(), vec![(old, ordinal)]),
        "publication suppresses only its own key's memory copy"
    );
}

/// The age trigger fires exactly at `seal_max_age`, and size takes priority.
///
/// Below `rotation_bytes` only the age trigger can fire: at `29s` the bucket
/// is not yet expired, at the configured `30s` it seals as
/// [`SealTriggerReason::Age`].
#[test]
fn age_trigger_seals_at_configured_thirty_seconds() {
    let seal_max_age = Duration::from_secs(30);
    let memtable = Memtable::new_with_config(1_000_000, seal_max_age);
    let key = make_test_seal_key();
    memtable
        .insert(&key, make_test_meta(1), make_test_batch(1))
        .expect("insert");
    let buckets = memtable.writable.write().expect("writable lock");
    let bucket = buckets.get(&key).expect("bucket");
    let opened = bucket.first_insert_at;
    assert_eq!(
        bucket.should_seal_at(opened + Duration::from_secs(29), 1_000_000, seal_max_age),
        None,
    );
    assert_eq!(
        bucket.should_seal_at(opened + seal_max_age, 1_000_000, seal_max_age),
        Some(SealTriggerReason::Age),
    );
}

/// Pressure victim selection accumulates keys until the low-water target is met.
///
/// # Panics
///
/// Panics if deterministic victim ordering cannot select enough writable
/// bytes. Owner clock and WAL preservation is proved in `shards`.
#[test]
fn pressure_victim_selection_reaches_low_water_target() {
    let first = make_test_seal_key();
    let second = SealKey::new(
        first.tenant,
        first.table.clone(),
        crate::test_support::day_partition(2026, 7, 15),
    );
    let now = Instant::now();
    let selected = Memtable::select_pressure_victims(
        vec![
            PressureCandidate {
                seal_key: first.clone(),
                writable_bytes: 200,
                first_insert_at: now,
                oldest_wal_lsn: Some(crate::scribe::wal::WalLsn::new(10)),
            },
            PressureCandidate {
                seal_key: second.clone(),
                writable_bytes: 100,
                first_insert_at: now,
                oldest_wal_lsn: Some(crate::scribe::wal::WalLsn::new(11)),
            },
        ],
        250,
    );
    assert_eq!(selected, vec![first, second]);
}

#[test]
fn stale_pressure_key_is_a_noop() {
    assert!(Memtable::select_pressure_victims(Vec::new(), 1).is_empty());
}

#[test]
fn memtable_freeze_produces_immutable_snapshot() {
    let memtable = Memtable::new();
    let seal_key = make_test_seal_key();

    // Insert 3 appends
    for i in 0..3 {
        let batch = make_test_batch(100);
        memtable
            .insert(&seal_key, make_test_meta(i), batch)
            .expect("insert");
    }

    // Freeze
    let frozen = memtable.freeze(&seal_key).expect("freeze");

    assert_eq!(frozen.row_count(), 300, "3 batches × 100 rows retained");
    assert_eq!(frozen.batches.len(), 3);
    assert_eq!(frozen.metas.len(), 3);
    assert_eq!(frozen.seal_key, seal_key);

    // Insert after freeze should go to a new bucket
    let batch = make_test_batch(50);
    memtable
        .insert(&seal_key, make_test_meta(10), batch)
        .expect("insert after freeze");

    assert_eq!(
        memtable.row_count(&seal_key).expect("row_count"),
        50,
        "new bucket has only the post-freeze append"
    );
}

#[test]
fn snapshot_detach_is_safe_during_concurrent_append_and_flush() {
    let memtable = Arc::new(Memtable::new());
    let seal_key = make_test_seal_key();
    memtable
        .insert(&seal_key, make_test_meta(1), make_test_batch(1))
        .expect("initial insert");
    let barrier = Arc::new(Barrier::new(2));
    let freezer_memtable = Arc::clone(&memtable);
    let freezer_key = seal_key.clone();
    let freezer_barrier = Arc::clone(&barrier);
    let freezer = std::thread::spawn(move || {
        freezer_barrier.wait();
        freezer_memtable.freeze(&freezer_key)
    });
    let inserter_memtable = Arc::clone(&memtable);
    let inserter_key = seal_key.clone();
    let inserter_barrier = Arc::clone(&barrier);
    let inserter = std::thread::spawn(move || {
        inserter_barrier.wait();
        inserter_memtable.insert(&inserter_key, make_test_meta(2), make_test_batch(1))
    });

    freezer.join().expect("freeze thread").expect("freeze");
    inserter.join().expect("append thread").expect("append");
    let stats = memtable.stats().expect("stats");
    assert_eq!(stats.writable_rows + stats.immutable_rows, 2);
    assert_eq!(stats.immutable_generations, 1);
}

#[test]
fn memtable_per_seal_key_isolation() {
    let memtable = Memtable::new();
    let tenant = crate::test_support::tenant();
    let table = TableRef::new(BifrostNamespace::Bifrost, "events");

    let key1 = SealKey::new(
        tenant,
        table.clone(),
        crate::test_support::day_partition(2026, 7, 14),
    );
    let key2 = SealKey::new(
        tenant,
        table,
        crate::test_support::day_partition(2026, 7, 15),
    );

    // Insert to key1
    for i in 0..3 {
        memtable
            .insert(&key1, make_test_meta(i), make_test_batch(100))
            .expect("insert key1");
    }

    // Insert to key2
    for i in 0..2 {
        memtable
            .insert(&key2, make_test_meta(i), make_test_batch(50))
            .expect("insert key2");
    }

    assert_eq!(memtable.row_count(&key1).expect("key1 count"), 300);
    assert_eq!(memtable.row_count(&key2).expect("key2 count"), 100);

    // Freeze key1
    let frozen1 = memtable.freeze(&key1).expect("freeze key1");
    assert_eq!(frozen1.row_count(), 300, "3 batches × 100 rows retained");

    // key2 untouched
    assert_eq!(
        memtable.row_count(&key2).expect("key2 count after freeze"),
        100
    );
}
