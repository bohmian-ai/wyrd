// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

use std::sync::Arc;

use crate::vortex::test_session::TestSegments;
use crate::vortex::test_session::assert_arrays_eq;
use arrow::array::ArrayRef as ArrowArrayRef;
use arrow::array::StringArray;
use arrow_schema::DataType;
use arrow_schema::Field;
use arrow_schema::Fields;
use datafusion::functions_variant::get::VariantGetPath;
use datafusion::functions_variant::get::VariantPathStep;
use parquet_variant_compute::VariantArray as ArrowVariantArray;
use parquet_variant_compute::json_to_variant;
use parquet_variant_compute::shred_variant;
use parquet_variant_compute::unshred_variant;
use parquet_variant_json::VariantToJson;
use std::sync::Mutex;
use vortex::array::ArrayContext;
use vortex::array::ArrayRef;
use vortex::array::IntoArray;
use vortex::array::MaskFuture;
use vortex::array::VortexSessionExecute;
use vortex::array::arrays::ChunkedArray;
use vortex::array::arrays::ConstantArray;
use vortex::arrow::ArrowExportOptions;
use vortex::arrow::ArrowSessionExt;
use vortex::encodings::parquet_variant::ParquetVariant;
use vortex::encodings::parquet_variant::ParquetVariantArrayExt;
use vortex::encodings::parquet_variant::to_parquet_variant_storage;
use vortex::error::VortexResult;
use vortex::error::vortex_err;
use vortex::expr::ArrayExprExt;
use vortex::expr::Expression;
use vortex::expr::ScalarFnExprExt;
use vortex::expr::root;
use vortex::functions::expr::variant_get;
use vortex::functions::variant_get::VariantPath;
use vortex::functions::variant_get::VariantPathElement;
use vortex::layout::LayoutReaderContext;
use vortex::layout::LayoutRef;
use vortex::layout::LayoutStrategy;
use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
use vortex::layout::layouts::table::TableStrategy;
use vortex::layout::segments::SegmentFuture;
use vortex::layout::segments::SegmentId;
use vortex::layout::segments::SegmentSource;
use vortex::layout::sequence::SequenceId;
use vortex::layout::sequence::SequentialArrayStreamExt;
use vortex::mask::Mask;
use vortex::session::VortexSession;
use vortex::utils::aliases::hash_set::HashSet;

use super::TYPED_VALUE_SLOT;
use super::VALUE_SLOT;
use super::WyrdVariant;
use super::get::WyrdVariantGet;
use super::get::WyrdVariantGetOptions;
use super::writer::WyrdVariantStrategy;
use crate::vortex::test_session::new_session;

/// Rows covering shredded, exceptional (residual-wrapped), missing, nested, SQL-null,
/// Variant-null and non-object values.
const ROWS: [Option<&str>; 8] = [
    Some(r#"{"a":1,"b":"x","c":{"d":true,"g":5},"http.status":200}"#),
    Some(r#"{"a":"text","b":"y","http.status":"bad"}"#),
    Some(r#"{"b":"z","e":[1,2]}"#),
    None,
    Some("null"),
    Some(r#"{"a":null}"#),
    Some("42"),
    Some(r#"{"c":{"d":false,"f":1}}"#),
];

fn session() -> VortexSession {
    let session = new_session();
    vortex::encodings::parquet_variant::initialize(&session);
    session
}

/// `ROWS` as unshredded Parquet Variant storage, or shredded with `a: Int64`, `b: Utf8`,
/// `c: {d: Boolean, g: Int64}` and the literal dotted key `http.status: Int64`.
fn variant_rows(session: &VortexSession, shredded: bool) -> VortexResult<ArrayRef> {
    let json: ArrowArrayRef = Arc::new(StringArray::from(ROWS.to_vec()));
    let mut arrow = json_to_variant(&json)?;
    if shredded {
        let object = |fields: Vec<Field>| DataType::Struct(Fields::from(fields));
        let schema = object(vec![
            Field::new("a", DataType::Int64, true),
            Field::new("b", DataType::Utf8, true),
            Field::new(
                "c",
                object(vec![
                    Field::new("d", DataType::Boolean, true),
                    Field::new("g", DataType::Int64, true),
                ]),
                true,
            ),
            Field::new("http.status", DataType::Int64, true),
        ]);
        arrow = shred_variant(&arrow, &schema)?;
    }
    ParquetVariant::from_arrow_variant(&arrow, &session.arrow())
}

fn path(keys: &[&str]) -> VariantPath {
    keys.iter()
        .map(|key| match key.parse::<u64>() {
            Ok(index) => VariantPathElement::Index(index),
            Err(_) => VariantPathElement::Field((*key).into()),
        })
        .collect()
}

/// A segment source that records every segment it is asked for.
struct RecordingSegments {
    inner: Arc<TestSegments>,
    requested: Mutex<Vec<SegmentId>>,
}

impl RecordingSegments {
    fn requested(&self) -> HashSet<SegmentId> {
        self.requested
            .lock()
            .expect("requested lock")
            .iter()
            .copied()
            .collect()
    }

    fn clear(&self) {
        self.requested.lock().expect("requested lock").clear();
    }
}

impl SegmentSource for RecordingSegments {
    fn request(&self, id: SegmentId) -> SegmentFuture {
        self.requested.lock().expect("requested lock").push(id);
        self.inner.request(id)
    }
}

async fn write(
    session: &VortexSession,
    array: ArrayRef,
) -> VortexResult<(Arc<RecordingSegments>, LayoutRef)> {
    let segments = Arc::new(TestSegments::default());
    let leaf = Arc::new(ChunkedLayoutStrategy::new(FlatLayoutStrategy::default()));
    let children = TableStrategy::new(Arc::<ChunkedLayoutStrategy>::clone(&leaf), leaf);
    let (ptr, eof) = SequenceId::root().split();
    let layout = WyrdVariantStrategy::new(Arc::new(children))
        .write_stream(
            ArrayContext::empty().into(),
            Arc::<TestSegments>::clone(&segments),
            array.to_array_stream().sequenced(ptr),
            eof,
            session,
        )
        .await?;
    let recording = Arc::new(RecordingSegments {
        inner: segments,
        requested: Mutex::new(Vec::new()),
    });
    Ok((recording, layout))
}

async fn read(
    session: &VortexSession,
    layout: &LayoutRef,
    segments: &Arc<RecordingSegments>,
    expr: Expression,
    mask: Mask,
) -> VortexResult<ArrayRef> {
    let reader = layout.new_reader(
        "".into(),
        Arc::<RecordingSegments>::clone(segments) as Arc<dyn SegmentSource>,
        session,
        &LayoutReaderContext::new(),
    )?;
    let expr = expr.bind(reader.dtype())?;
    reader
        .projection_evaluation(&(0..layout.row_count()), &expr, MaskFuture::ready(mask))?
        .await
}

/// Assert both Variant arrays hold the same logical rows, whatever their storage shape: the same
/// SQL nulls, and values that render to the same JSON, so that `1` stored as `Int8` equals `1`
/// shredded as `Int64` while a Variant null still differs from a SQL null.
fn assert_rows_eq(
    session: &VortexSession,
    actual: &ArrayRef,
    expected: &ArrayRef,
) -> VortexResult<()> {
    assert_eq!(actual.dtype(), expected.dtype());
    let actual = unshredded(session, actual)?;
    let expected = unshredded(session, expected)?;
    assert_eq!(actual.len(), expected.len());
    for row in 0..actual.len() {
        let json = |array: &ArrowVariantArray| {
            (!array.is_null(row))
                .then(|| array.value(row).to_json_string())
                .transpose()
        };
        assert_eq!(json(&actual)?, json(&expected)?, "row {row} differs");
    }
    Ok(())
}

/// `array` as unshredded Arrow Variant storage.
fn unshredded(session: &VortexSession, array: &ArrayRef) -> VortexResult<ArrowVariantArray> {
    let mut ctx = session.create_execution_ctx();
    let storage = to_parquet_variant_storage(array.clone(), &mut ctx)?;
    let arrow = storage
        .as_::<ParquetVariant>()
        .to_arrow(&ArrowExportOptions::default(), &mut ctx)?;
    Ok(unshred_variant(&arrow)?)
}

/// Every storage shape reads back the values that were written.
async fn test_full_round_trip_case(shredded: bool, chunked: bool) -> VortexResult<()> {
    let session = session();
    let rows = variant_rows(&session, shredded)?;
    let input = if chunked {
        ChunkedArray::try_new(
            vec![rows.slice(0..3)?, rows.slice(3..8)?],
            rows.dtype().clone(),
        )?
        .into_array()
    } else {
        rows.clone()
    };
    let (segments, layout) = write(&session, input).await?;
    assert!(layout.is::<WyrdVariant>());
    assert_eq!(
        layout.slot(TYPED_VALUE_SLOT)?.is_some(),
        shredded,
        "typed_value is stored exactly when the input was shredded"
    );

    let all = read(&session, &layout, &segments, root(), Mask::new_true(8)).await?;
    assert_rows_eq(&session, &all, &rows)?;

    let selected = Mask::from_iter([true, false, false, true, true, false, false, true]);
    let some = read(&session, &layout, &segments, root(), selected.clone()).await?;
    assert_rows_eq(&session, &some, &rows.filter(selected)?)
}

#[tokio::test]
async fn test_full_round_trip() -> VortexResult<()> {
    // canonical
    test_full_round_trip_case(false, false).await?;
    // shredded
    test_full_round_trip_case(true, false).await?;
    // shredded_chunks
    test_full_round_trip_case(true, true).await?;
    Ok(())
}

/// A non-null constant Variant column is written through its unshredded bytes.
#[tokio::test]
async fn test_constant_round_trip() -> VortexResult<()> {
    let session = session();
    let value =
        variant_rows(&session, false)?.execute_scalar(0, &mut session.create_execution_ctx())?;
    let constant = ConstantArray::new(value, 5).into_array();
    let (segments, layout) = write(&session, constant.clone()).await?;
    let read = read(&session, &layout, &segments, root(), Mask::new_true(5)).await?;
    assert_rows_eq(&session, &read, &constant)
}

/// Which extraction a test applies to the Variant root.
#[derive(Clone, Copy, Debug)]
enum Extract {
    /// Vortex's `variant_get`.
    Vortex,
    /// DataFusion's `variant_get`, as the converter pushes it into the scan.
    DataFusion,
    /// DataFusion's `variant_get_text`, as the converter pushes it into the scan.
    DataFusionText,
}

impl Extract {
    fn expr(self, keys: &[&str]) -> VortexResult<Expression> {
        let steps = keys
            .iter()
            .map(|key| match key.parse::<i64>() {
                Ok(index) => VariantPathStep::Index(index),
                Err(_) => VariantPathStep::Key((*key).to_owned()),
            })
            .collect();
        let datafusion = |text| -> VortexResult<Expression> {
            let path = VariantGetPath::new(steps).ok_or_else(|| vortex_err!("empty path"))?;
            Ok(WyrdVariantGet.new_expr(WyrdVariantGetOptions::new(path, text), [root()]))
        };
        match self {
            Self::Vortex => Ok(variant_get(root(), path(keys), None)),
            Self::DataFusion => datafusion(false),
            Self::DataFusionText => datafusion(true),
        }
    }
}

/// Assert two extraction results hold the same rows: Variants by [`assert_rows_eq`], text exactly.
fn assert_extracted_eq(
    session: &VortexSession,
    actual: &ArrayRef,
    expected: &ArrayRef,
) -> VortexResult<()> {
    if expected.dtype().is_variant() {
        return assert_rows_eq(session, actual, expected);
    }
    assert_arrays_eq(actual, expected, &mut session.create_execution_ctx());
    Ok(())
}

/// Extracting literal paths from only the needed children gives the same rows as extracting them
/// from the complete column, including missing keys, Variant nulls and SQL nulls, for Vortex's
/// extraction and for DataFusion's as the converter pushes it into the scan.
async fn test_partial_extraction_matches_full_case(
    keys: &[&str],
    extract: Extract,
) -> VortexResult<()> {
    let session = session();
    let rows = variant_rows(&session, true)?;
    let (segments, layout) = write(&session, rows.clone()).await?;
    let expr = extract.expr(keys)?;
    let expected = rows
        .apply(&expr)?
        .execute::<ArrayRef>(&mut session.create_execution_ctx())?;

    let partial = read(
        &session,
        &layout,
        &segments,
        expr.clone(),
        Mask::new_true(8),
    )
    .await?;
    assert_extracted_eq(&session, &partial, &expected)?;

    let selected = Mask::from_iter([false, true, true, true, false, true, true, false]);
    let partial = read(&session, &layout, &segments, expr, selected.clone()).await?;
    assert_extracted_eq(&session, &partial, &expected.filter(selected)?)
}

#[tokio::test]
async fn test_partial_extraction_matches_full() -> VortexResult<()> {
    let paths: [&[&str]; 8] = [
        &["a"],
        &["b"],
        &["c", "d"],
        &["c", "f"],
        &["e"],
        &["e", "1"],
        &["zzz"],
        &["http.status"],
    ];
    for keys in paths {
        for extract in [
            Extract::Vortex,
            Extract::DataFusion,
            Extract::DataFusionText,
        ] {
            test_partial_extraction_matches_full_case(keys, extract).await?;
        }
    }
    Ok(())
}

/// Extracting a shredded path reads its own subtree and none of the residual or of any unrelated
/// shredded sibling at any depth, for Vortex's extraction and for DataFusion's as the converter
/// pushes it into the scan, including `variant_get_text(attrs, 'http.status')` whose key holds a
/// literal dot.
async fn test_extraction_skips_unrelated_children_case(
    keys: &[&str],
    siblings: &[&[&str]],
    extract: Extract,
) -> VortexResult<()> {
    let session = session();
    let (segments, layout) = write(&session, variant_rows(&session, true)?).await?;
    let residual = subtree_segments(
        &layout
            .slot(VALUE_SLOT)?
            .ok_or_else(|| vortex_err!("residual value is absent"))?,
    )?;

    segments.clear();
    read(
        &session,
        &layout,
        &segments,
        extract.expr(keys)?,
        Mask::new_true(8),
    )
    .await?;
    let requested = segments.requested();
    assert!(
        !requested.is_disjoint(&typed_segments(&layout, keys)?),
        "did not read {keys:?}"
    );
    assert!(requested.is_disjoint(&residual), "read the residual");
    for sibling in siblings {
        assert!(
            requested.is_disjoint(&typed_segments(&layout, sibling)?),
            "read sibling {sibling:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn test_extraction_skips_unrelated_children() -> VortexResult<()> {
    let cases: [(&[&str], &[&[&str]]); 3] = [
        // key
        (&["a"], &[&["b"], &["c"], &["http.status"]]),
        // dotted_key
        (&["http.status"], &[&["a"], &["b"], &["c"]]),
        // nested_key
        (
            &["c", "d"],
            &[&["a"], &["b"], &["c", "g"], &["http.status"]],
        ),
    ];
    for (keys, siblings) in cases {
        for extract in [
            Extract::Vortex,
            Extract::DataFusion,
            Extract::DataFusionText,
        ] {
            test_extraction_skips_unrelated_children_case(keys, siblings, extract).await?;
        }
    }
    Ok(())
}

/// The segments of the shredded field at object path `keys` in `layout`'s `typed_value`.
fn typed_segments(layout: &LayoutRef, keys: &[&str]) -> VortexResult<HashSet<SegmentId>> {
    let mut node = layout
        .slot(TYPED_VALUE_SLOT)?
        .ok_or_else(|| vortex_err!("typed_value is absent"))?;
    for (depth, key) in keys.iter().enumerate() {
        if depth > 0 {
            node = struct_field(&node, "typed_value")?;
        }
        node = struct_field(&node, key)?;
    }
    subtree_segments(&node)
}

/// The child layout of struct field `name`.
fn struct_field(layout: &LayoutRef, name: &str) -> VortexResult<LayoutRef> {
    let idx = layout
        .dtype()
        .as_struct_fields_opt()
        .and_then(|fields| fields.find(name))
        .ok_or_else(|| vortex_err!("no struct field {name}"))?;
    // Struct slot 0 is validity; field `i` is slot `i + 1`.
    layout
        .slot(idx + 1)?
        .ok_or_else(|| vortex_err!("struct field {name} is absent"))
}

fn subtree_segments(layout: &LayoutRef) -> VortexResult<HashSet<SegmentId>> {
    let mut segments = HashSet::new();
    for layout in layout.depth_first_traversal() {
        segments.extend(layout?.segment_ids());
    }
    Ok(segments)
}

/// The `typed_value` of a Variant whose `a` is shredded as `a_type`.
fn shredded_a(a_type: &DataType) -> DataType {
    DataType::Struct(Fields::from(vec![Field::new("a", a_type.clone(), true)]))
}

/// Typed Variant statistics prune a zone only when its residual is all null and the comparison
/// fits the shredded type: the zone holding a residual `"10"` is always read and its row still
/// matches, an all-typed zone outside the literal is skipped whether `a` is shredded as `Int64`
/// or narrowed to `Int16` or `Int8`, a `Utf8` comparison against an integer shredding prunes
/// nothing, a `BIGINT` literal outside an `Int8` leaf's range prunes every all-typed zone and
/// matches nothing, and the scan returns the same rows as the filter over every row.
#[tokio::test]
async fn test_typed_variant_statistics_prune_only_with_all_null_residuals() -> VortexResult<()> {
    for a_type in [DataType::Int64, DataType::Int16, DataType::Int8] {
        typed_statistics_prune_at(&a_type).await?;
    }
    Ok(())
}

/// Runs the cases of [`test_typed_variant_statistics_prune_only_with_all_null_residuals`] with
/// `a` shredded as `a_type`, over three two-row zones.
async fn typed_statistics_prune_at(a_type: &DataType) -> VortexResult<()> {
    use vortex::VortexSessionDefault;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::arrays::StructArray;
    use vortex::array::builtins::ArrayBuiltins;
    use vortex::array::dtype::DType;
    use vortex::array::dtype::FieldNames;
    use vortex::array::dtype::Nullability;
    use vortex::array::dtype::PType;
    use vortex::array::scalar_fn::builtin::operators::CompareOperator;
    use vortex::array::stream::ArrayStreamExt;
    use vortex::array::validity::Validity;
    use vortex::buffer::ByteBufferMut;
    use vortex::expr::cast;
    use vortex::expr::compare;
    use vortex::expr::get_item;
    use vortex::expr::lit;
    use vortex::file::OpenOptionsSessionExt;
    use vortex::file::WriteOptionsSessionExt;
    use vortex::file::WriteStrategyBuilder;

    use crate::vortex::edition::initialize;
    use crate::vortex::edition::wyrd_table_strategy;

    let session = VortexSession::default();
    initialize(&session)?;
    let json: ArrowArrayRef = Arc::new(StringArray::from(vec![
        r#"{"a":1}"#,
        r#"{"a":2}"#,
        r#"{"a":10}"#,
        r#"{"a":"10"}"#,
        r#"{"a":20}"#,
        r#"{"a":21}"#,
    ]));
    let variant = ParquetVariant::from_arrow_variant(
        &shred_variant(&json_to_variant(&json)?, &shredded_a(a_type))?,
        &session.arrow(),
    )?;
    let table = StructArray::try_new(
        FieldNames::from(["id", "v"]),
        vec![PrimitiveArray::from_iter(1..=6i64).into_array(), variant],
        6,
        Validity::NonNullable,
    )?
    .into_array();
    let strategy = WriteStrategyBuilder::from_session(&session)
        .with_row_block_size(2)
        .with_table_customizer(|table| wyrd_table_strategy(table, &[]))
        .build();
    let mut bytes = ByteBufferMut::empty();
    session
        .write_options()
        .with_strategy(strategy)
        .write(&mut bytes, table.to_array_stream())
        .await?;
    let file = session.open_options().open_buffer(bytes.freeze())?;
    let reader = file.layout_reader()?;

    let a = VariantGetPath::new(vec![VariantPathStep::Key("a".to_owned())])
        .ok_or_else(|| vortex_err!("path a"))?;
    let text = || {
        WyrdVariantGet.new_expr(
            WyrdVariantGetOptions::new(a.clone(), true),
            [get_item("v", root())],
        )
    };
    let number = || cast(text(), DType::Primitive(PType::I64, Nullability::Nullable));
    let eq = |left: Expression, right: Expression| compare(CompareOperator::Eq, left, right);
    let cases = [
        (eq(number(), lit(2_i64)), vec![0, 1], vec![2_i64]),
        (eq(number(), lit(10_i64)), vec![1], vec![3, 4]),
        (eq(text(), lit("2")), vec![0, 1, 2], vec![2]),
        (eq(number(), lit(1_000_i64)), vec![1], vec![]),
    ];
    let mut exec = session.create_execution_ctx();
    let ids =
        |array: &ArrayRef, exec: &mut vortex::array::ExecutionCtx| -> VortexResult<Vec<i64>> {
            let ids = array.clone().apply(&get_item("id", root()))?;
            (0..ids.len())
                .map(|row| {
                    i64::try_from(&ids.execute_scalar(row, exec)?)
                        .map_err(|error| vortex_err!("id {row}: {error}"))
                })
                .collect()
        };
    for (filter, retained, expected) in cases {
        let bound = filter.bind(file.dtype())?;
        let mask = reader
            .pruning_evaluation(&(0..6), &bound, Mask::new_true(6))?
            .await?;
        let zones: Vec<usize> = (0..3).filter(|zone| mask.value(zone * 2)).collect();
        assert_eq!(zones, retained, "{filter} at {a_type}");

        let pruned = file
            .scan()?
            .with_filter(bound)
            .into_array_stream()?
            .read_all()
            .await?;
        assert_eq!(
            ids(&pruned, &mut exec)?,
            expected,
            "{filter} at {a_type} pruning=true"
        );
        let matches = table
            .clone()
            .apply(&filter)?
            .fill_null(false)?
            .execute::<Mask>(&mut exec)?;
        let unpruned: Vec<i64> = (1..=6)
            .zip(0..6)
            .filter(|(_, row)| matches.value(*row))
            .map(|(id, _)| id)
            .collect();
        assert_eq!(unpruned, expected, "{filter} at {a_type} pruning=false");
    }
    Ok(())
}

/// Compound predicates (`AND`, `OR`, `BETWEEN`, `IN`) over one Variant column prune shredded
/// zones just as DataFusion's `PruningPredicate` does over Parquet shredded leaves, and a
/// non-nullable cast target does not fail pruning evaluation on an all-null `typed_value` leaf.
#[tokio::test]
async fn compound_variant_predicates_prune_zones_for_and_or_between_and_in() -> VortexResult<()> {
    use arrow_schema::Field;
    use arrow_schema::Fields;
    use vortex::VortexSessionDefault;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::arrays::StructArray;
    use vortex::array::dtype::DType;
    use vortex::array::dtype::FieldNames;
    use vortex::array::dtype::Nullability;
    use vortex::array::dtype::PType;
    use vortex::array::scalar::Scalar;
    use vortex::array::scalar_fn::builtin::operators::CompareOperator;
    use vortex::array::validity::Validity;
    use vortex::buffer::ByteBufferMut;
    use vortex::expr::and;
    use vortex::expr::cast;
    use vortex::expr::compare;
    use vortex::expr::get_item;
    use vortex::expr::lit;
    use vortex::expr::or;
    use vortex::file::OpenOptionsSessionExt;
    use vortex::file::WriteOptionsSessionExt;
    use vortex::file::WriteStrategyBuilder;
    use vortex::functions::between::Between;
    use vortex::functions::between::BetweenOptions;
    use vortex::functions::between::StrictComparison;
    use vortex::functions::expr::in_list_of;

    use crate::vortex::edition::initialize;
    use crate::vortex::edition::wyrd_table_strategy;

    let session = VortexSession::default();
    initialize(&session)?;
    let shredding = DataType::Struct(Fields::from(vec![
        Field::new("a", DataType::Int64, true),
        Field::new("b", DataType::Utf8, true),
    ]));
    // 4 zones of 2 rows each; zone 3 has `a` all-null in typed_value (only `b` present) so we
    // also exercise non-nullable cast target pruning on an all-null typed leaf.
    let json: ArrowArrayRef = Arc::new(StringArray::from(vec![
        r#"{"a": 1, "b": "x"}"#,
        r#"{"a": 2, "b": "x"}"#,
        r#"{"a": 10, "b": "y"}"#,
        r#"{"a": 20, "b": "y"}"#,
        r#"{"a": 100, "b": "z"}"#,
        r#"{"a": 200, "b": "z"}"#,
        r#"{"b": "w"}"#,
        r#"{"b": "w"}"#,
    ]));
    let variant = ParquetVariant::from_arrow_variant(
        &shred_variant(&json_to_variant(&json)?, &shredding)?,
        &session.arrow(),
    )?;
    let table = StructArray::try_new(
        FieldNames::from(["id", "v"]),
        vec![PrimitiveArray::from_iter(1..=8i64).into_array(), variant],
        8,
        Validity::NonNullable,
    )?
    .into_array();
    let strategy = WriteStrategyBuilder::from_session(&session)
        .with_row_block_size(2)
        .with_table_customizer(|table| wyrd_table_strategy(table, &[]))
        .build();
    let mut bytes = ByteBufferMut::empty();
    session
        .write_options()
        .with_strategy(strategy)
        .write(&mut bytes, table.to_array_stream())
        .await?;
    let file = session.open_options().open_buffer(bytes.freeze())?;
    let reader = file.layout_reader()?;

    let path = |key: &str| {
        VariantGetPath::new(vec![VariantPathStep::Key(key.to_owned())]).expect("non-empty path")
    };
    let text = |key: &str| {
        WyrdVariantGet.new_expr(
            WyrdVariantGetOptions::new(path(key), true),
            [get_item("v", root())],
        )
    };
    let a_i64 = || {
        cast(
            text("a"),
            DType::Primitive(PType::I64, Nullability::Nullable),
        )
    };
    let a_i64_non_null = || {
        cast(
            text("a"),
            DType::Primitive(PType::I64, Nullability::NonNullable),
        )
    };
    let b_utf8 = || text("b");
    let cmp = |op, l, r| compare(op, l, r);

    let in_expr = in_list_of(
        a_i64(),
        DType::Primitive(PType::I64, Nullability::Nullable),
        vec![
            Scalar::primitive(1_i64, Nullability::Nullable),
            Scalar::primitive(200_i64, Nullability::Nullable),
        ],
    )?;

    let between_expr = Between.new_expr(
        BetweenOptions {
            lower_strict: StrictComparison::NonStrict,
            upper_strict: StrictComparison::NonStrict,
        },
        [a_i64(), lit(10_i64), lit(25_i64)],
    );

    let cases: Vec<(&str, Expression, Vec<usize>)> = vec![
        (
            "AND range on one key",
            and(
                cmp(CompareOperator::Gte, a_i64(), lit(10_i64)),
                cmp(CompareOperator::Lt, a_i64(), lit(50_i64)),
            ),
            vec![1],
        ),
        (
            "AND across two keys",
            and(
                cmp(CompareOperator::Gte, a_i64(), lit(10_i64)),
                cmp(CompareOperator::Eq, b_utf8(), lit("z")),
            ),
            vec![2],
        ),
        (
            "OR on one key",
            or(
                cmp(CompareOperator::Eq, a_i64(), lit(1_i64)),
                cmp(CompareOperator::Eq, a_i64(), lit(100_i64)),
            ),
            vec![0, 2],
        ),
        (
            "OR across two keys",
            or(
                cmp(CompareOperator::Eq, a_i64(), lit(2_i64)),
                cmp(CompareOperator::Eq, b_utf8(), lit("z")),
            ),
            vec![0, 2],
        ),
        ("BETWEEN", between_expr, vec![1]),
        ("IN list", in_expr, vec![0, 2]),
        (
            "non-nullable cast target over all-null zone",
            cmp(CompareOperator::Eq, a_i64_non_null(), lit(10_i64)),
            vec![1],
        ),
    ];

    for (label, filter, retained) in cases {
        let bound = filter.bind(file.dtype())?;
        let mask = reader
            .pruning_evaluation(&(0..8), &bound, Mask::new_true(8))?
            .await?;
        let zones: Vec<usize> = (0..4).filter(|zone| mask.value(zone * 2)).collect();
        assert_eq!(zones, retained, "case {label:?}: {filter}");
    }
    Ok(())
}

/// `variant_get` (not only `variant_get_text`) and `IS NULL` / `IS NOT NULL` predicates prune
/// zones accurately while preserving JSON `null` vs. SQL `NULL` vs. absent-key semantics.
#[tokio::test]
async fn test_variant_get_and_is_null_prune_zones() -> VortexResult<()> {
    use vortex::VortexSessionDefault;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::arrays::StructArray;
    use vortex::array::builtins::ArrayBuiltins;
    use vortex::array::dtype::FieldNames;
    use vortex::array::stream::ArrayStreamExt;
    use vortex::array::validity::Validity;
    use vortex::buffer::ByteBufferMut;
    use vortex::expr::get_item;
    use vortex::expr::is_not_null;
    use vortex::expr::not;
    use vortex::file::OpenOptionsSessionExt;
    use vortex::file::WriteOptionsSessionExt;
    use vortex::file::WriteStrategyBuilder;
    use vortex::functions::expr::is_null;

    use crate::vortex::edition::initialize;
    use crate::vortex::edition::wyrd_table_strategy;

    let session = VortexSession::default();
    initialize(&session)?;
    let shredding = DataType::Struct(Fields::from(vec![
        Field::new("a", DataType::Utf8, true),
        Field::new("b", DataType::Int64, true),
    ]));
    // 6 zones of 2 rows each:
    // Zone 0 (rows 0..2): `a` present and shredded in every row (all-null residual)
    // Zone 1 (rows 2..4): `a` present in row 2, absent in row 3
    // Zone 2 (rows 4..6): `a` absent in every row (both typed_value and residual all-null)
    // Zone 3 (rows 6..8): `a` is explicit JSON `null` (residual non-null, typed_value null)
    // Zone 4 (rows 8..10): outer SQL NULL in row 8, shredded `a` in row 9
    // Zone 5 (rows 10..12): outer SQL NULL in every row
    let json: ArrowArrayRef = Arc::new(StringArray::from(vec![
        Some(r#"{"a":"us-east-1","b":1}"#),
        Some(r#"{"a":"eu-west-1","b":2}"#),
        Some(r#"{"a":"ap-south-1","b":3}"#),
        Some(r#"{"b":4}"#),
        Some(r#"{"b":5}"#),
        Some(r#"{"b":6}"#),
        Some(r#"{"a":null,"b":7}"#),
        Some(r#"{"a":null,"b":8}"#),
        None,
        Some(r#"{"a":"us-west-2","b":10}"#),
        None,
        None,
    ]));
    let variant = ParquetVariant::from_arrow_variant(
        &shred_variant(&json_to_variant(&json)?, &shredding)?,
        &session.arrow(),
    )?;
    let table = StructArray::try_new(
        FieldNames::from(["id", "v"]),
        vec![PrimitiveArray::from_iter(1..=12i64).into_array(), variant],
        12,
        Validity::NonNullable,
    )?
    .into_array();
    let strategy = WriteStrategyBuilder::from_session(&session)
        .with_row_block_size(2)
        .with_table_customizer(|table| wyrd_table_strategy(table, &[]))
        .build();
    let mut bytes = ByteBufferMut::empty();
    session
        .write_options()
        .with_strategy(strategy)
        .write(&mut bytes, table.to_array_stream())
        .await?;
    let file = session.open_options().open_buffer(bytes.freeze())?;
    let reader = file.layout_reader()?;

    let a_path = VariantGetPath::new(vec![VariantPathStep::Key("a".to_owned())])
        .ok_or_else(|| vortex_err!("path a"))?;
    let v_get = |text: bool| {
        WyrdVariantGet.new_expr(
            WyrdVariantGetOptions::new(a_path.clone(), text),
            [get_item("v", root())],
        )
    };

    let cases: Vec<(&str, Expression, Vec<usize>, Vec<i64>)> = vec![
        (
            "variant_get IS NOT NULL",
            is_not_null(v_get(false)),
            // Zone 5 pruned (all outer SQL NULL); arrow-rs/DataFusion emits Variant::Null for
            // absent shredded keys in valid objects, so Zones 0..=4 are non-null Variants.
            vec![0, 1, 2, 3, 4],
            vec![1, 2, 3, 4, 5, 6, 7, 8, 10],
        ),
        (
            "variant_get_text IS NOT NULL",
            is_not_null(v_get(true)),
            // Zone 2 (absent) and Zone 5 (outer SQL NULL) pruned; Zone 3 kept conservatively
            // (residual non-null) and filtered out at execution.
            vec![0, 1, 3, 4],
            vec![1, 2, 3, 10],
        ),
        (
            "variant_get IS NULL",
            is_null(v_get(false)),
            // Zone 0 pruned (all outer rows valid and all `a` typed non-null); Zones 1..=5 kept
            // conservatively and filtered to exact SQL NULL rows [9, 11, 12].
            vec![1, 2, 3, 4, 5],
            vec![9, 11, 12],
        ),
        (
            "variant_get_text IS NULL",
            is_null(v_get(true)),
            // Zone 0 pruned (all outer rows valid and all `a` typed non-null); Zone 3 kept
            // (JSON null renders as SQL NULL in variant_get_text).
            vec![1, 2, 3, 4, 5],
            vec![4, 5, 6, 7, 8, 9, 11, 12],
        ),
        (
            "NOT (variant_get IS NULL)",
            not(is_null(v_get(false))),
            vec![0, 1, 2, 3, 4],
            vec![1, 2, 3, 4, 5, 6, 7, 8, 10],
        ),
        (
            "NOT (variant_get_text IS NOT NULL)",
            not(is_not_null(v_get(true))),
            vec![1, 2, 3, 4, 5],
            vec![4, 5, 6, 7, 8, 9, 11, 12],
        ),
    ];

    let mut exec = session.create_execution_ctx();
    let ids =
        |array: &ArrayRef, exec: &mut vortex::array::ExecutionCtx| -> VortexResult<Vec<i64>> {
            let ids = array.clone().apply(&get_item("id", root()))?;
            (0..ids.len())
                .map(|row| {
                    i64::try_from(&ids.execute_scalar(row, exec)?)
                        .map_err(|error| vortex_err!("id {row}: {error}"))
                })
                .collect()
        };

    for (label, filter, retained, expected) in cases {
        let bound = filter.bind(file.dtype())?;
        let mask = reader
            .pruning_evaluation(&(0..12), &bound, Mask::new_true(12))?
            .await?;
        let zones: Vec<usize> = (0..6).filter(|zone| mask.value(zone * 2)).collect();
        assert_eq!(zones, retained, "pruning zones for {label}");

        let pruned = file
            .scan()?
            .with_filter(bound)
            .into_array_stream()?
            .read_all()
            .await?;
        assert_eq!(
            ids(&pruned, &mut exec)?,
            expected,
            "pruned scan rows for {label}"
        );
        let matches = table
            .clone()
            .apply(&filter)?
            .fill_null(false)?
            .execute::<Mask>(&mut exec)?;
        let unpruned: Vec<i64> = (1..=12)
            .zip(0..12)
            .filter(|(_, row)| matches.value(*row))
            .map(|(id, _)| id)
            .collect();
        assert_eq!(unpruned, expected, "unpruned rows for {label}");
    }
    Ok(())
}

/// `VariantReader::register_splits` registers splits only for children referenced by `field_mask`
/// instead of walking all 4 children unconditionally.
#[tokio::test]
async fn test_register_splits_respects_field_mask() -> VortexResult<()> {
    use vortex::array::dtype::FieldMask;
    use vortex::array::dtype::FieldPath;
    use vortex::layout::RowSplits;
    use vortex::layout::SplitRange;

    let session = session();
    let rows = variant_rows(&session, true)?;
    // Build a chunked Variant with 2 chunks of different sizes (3 + 5 rows), so each child layout
    // registers split boundaries at 3 and 8.
    let chunked = ChunkedArray::try_new(
        vec![rows.slice(0..3)?, rows.slice(3..8)?],
        rows.dtype().clone(),
    )?
    .into_array();
    let (segments, layout) = write(&session, chunked).await?;
    let reader = layout.new_reader(
        "".into(),
        Arc::<RecordingSegments>::clone(&segments) as Arc<dyn SegmentSource>,
        &session,
        &LayoutReaderContext::new(),
    )?;

    // Empty field_mask registers no splits at all.
    let mut empty_splits = RowSplits::new_capacity(16);
    reader.register_splits(&[], &SplitRange::root(0..8)?, &mut empty_splits)?;
    assert!(
        empty_splits.into_sorted_deduped().is_empty(),
        "empty field_mask should register no splits"
    );

    // Selecting only `typed_value` succeeds and registers the split boundaries.
    let mut typed_splits = RowSplits::new_capacity(16);
    reader.register_splits(
        &[FieldMask::Prefix(FieldPath::from_name("typed_value"))],
        &SplitRange::root(0..8)?,
        &mut typed_splits,
    )?;
    assert_eq!(typed_splits.into_sorted_deduped(), vec![3, 8]);

    // Selecting an unknown child name returns an error (proving field_mask is inspected).
    let mut unknown_splits = RowSplits::new_capacity(16);
    let err = reader.register_splits(
        &[FieldMask::Prefix(FieldPath::from_name("nonexistent"))],
        &SplitRange::root(0..8)?,
        &mut unknown_splits,
    );
    assert!(
        err.is_err(),
        "unknown child in field_mask should be rejected"
    );
    Ok(())
}

/// Segment-level assertion (no object-store range coalescing): evaluating `region = 'us-east-1'`,
/// `region IS NOT NULL`, `region IS NULL`, `CAST(status AS BIGINT) = 200`, and `SELECT region`
/// over a `ZonedLayout`-backed `wyrd.variant.v1` column with all-null path-local residuals reads
/// ONLY the selected `typed_value` leaf (and outer `validity` when outer SQL nulls exist),
/// leaving `metadata`, root residual `value`, path-local residual data segments, and sibling
/// shredded leaves completely unread.
#[tokio::test]
async fn test_all_null_residual_never_requests_metadata_or_residual_segments() -> VortexResult<()> {
    use vortex::VortexSessionDefault;
    use vortex::array::dtype::DType;
    use vortex::array::dtype::Nullability;
    use vortex::array::dtype::PType;
    use vortex::array::scalar_fn::builtin::operators::CompareOperator;
    use vortex::expr::cast;
    use vortex::expr::compare;
    use vortex::expr::is_not_null;
    use vortex::expr::lit;
    use vortex::functions::expr::is_null;
    use vortex::layout::layouts::zoned::Zoned;
    use vortex::layout::layouts::zoned::writer::ZonedLayoutOptions;
    use vortex::layout::layouts::zoned::writer::ZonedStrategy;

    use super::METADATA_SLOT;
    use crate::vortex::edition::initialize;

    let session = VortexSession::default();
    initialize(&session)?;
    let shredding = DataType::Struct(Fields::from(vec![
        Field::new("region", DataType::Utf8, true),
        Field::new("status", DataType::Int64, true),
        Field::new("sibling", DataType::Utf8, true),
    ]));
    let json: ArrowArrayRef = Arc::new(StringArray::from(vec![
        Some(r#"{"region":"us-east-1","status":200,"sibling":"s0","custom.k":"v0"}"#),
        Some(r#"{"region":"eu-west-1","status":404,"sibling":"s1","custom.k":"v1"}"#),
        Some(r#"{"status":500,"sibling":"s2","custom.k":"v2"}"#),
        None,
    ]));
    let variant = ParquetVariant::from_arrow_variant(
        &shred_variant(&json_to_variant(&json)?, &shredding)?,
        &session.arrow(),
    )?;

    let segments = Arc::new(TestSegments::default());
    let flat: Arc<dyn LayoutStrategy> =
        Arc::new(ChunkedLayoutStrategy::new(FlatLayoutStrategy::default()));
    let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
        Arc::clone(&flat),
        Arc::clone(&flat),
        ZonedLayoutOptions {
            block_size: std::num::NonZero::new(2).expect("non-zero block size"),
            ..Default::default()
        },
    ));
    let children = TableStrategy::new(Arc::clone(&zoned), zoned);
    let chunked = ChunkedArray::try_new(
        vec![variant.slice(0..2)?, variant.slice(2..4)?],
        variant.dtype().clone(),
    )?
    .into_array();
    let (ptr, eof) = SequenceId::root().split();
    let layout = WyrdVariantStrategy::new(Arc::new(children))
        .write_stream(
            ArrayContext::empty().into(),
            Arc::<TestSegments>::clone(&segments),
            chunked.to_array_stream().sequenced(ptr),
            eof,
            &session,
        )
        .await?;
    let recording = Arc::new(RecordingSegments {
        inner: segments,
        requested: Mutex::new(Vec::new()),
    });

    let metadata_segs = subtree_segments(
        &layout
            .slot(METADATA_SLOT)?
            .ok_or_else(|| vortex_err!("metadata absent"))?,
    )?;
    let root_value_segs = subtree_segments(
        &layout
            .slot(VALUE_SLOT)?
            .ok_or_else(|| vortex_err!("root value absent"))?,
    )?;
    let sibling_segs = typed_segments(&layout, &["sibling"])?;
    // `ZonedLayout` slot 0 is the data child; slot 1 is the zone-map stats table.
    let region_node = struct_field(
        &layout
            .slot(TYPED_VALUE_SLOT)?
            .ok_or_else(|| vortex_err!("typed_value absent"))?,
        "region",
    )?;
    let region_res_layout = struct_field(&region_node, "value")?;
    assert!(region_res_layout.is::<Zoned>());
    let region_res_data_segs = subtree_segments(
        &region_res_layout
            .slot(0)?
            .ok_or_else(|| vortex_err!("region residual data child absent"))?,
    )?;

    let region_path = VariantGetPath::new(vec![VariantPathStep::Key("region".to_owned())])
        .ok_or_else(|| vortex_err!("path region"))?;
    let status_path = VariantGetPath::new(vec![VariantPathStep::Key("status".to_owned())])
        .ok_or_else(|| vortex_err!("path status"))?;
    let region_text = WyrdVariantGet.new_expr(
        WyrdVariantGetOptions::new(region_path.clone(), true),
        [root()],
    );
    let region_val =
        WyrdVariantGet.new_expr(WyrdVariantGetOptions::new(region_path, false), [root()]);
    let status_i64 = cast(
        WyrdVariantGet.new_expr(WyrdVariantGetOptions::new(status_path, true), [root()]),
        DType::Primitive(PType::I64, Nullability::Nullable),
    );

    let exprs: [(&str, Expression); 5] = [
        (
            "region = 'us-east-1'",
            compare(CompareOperator::Eq, region_text.clone(), lit("us-east-1")),
        ),
        ("region -> IS NOT NULL", is_not_null(region_val.clone())),
        ("region -> IS NULL", is_null(region_val)),
        ("SELECT region", region_text),
        (
            "CAST(status AS BIGINT) = 200",
            compare(CompareOperator::Eq, status_i64, lit(200_i64)),
        ),
    ];

    for (label, expr) in exprs {
        recording.clear();
        let actual = read(
            &session,
            &layout,
            &recording,
            expr.clone(),
            Mask::new_true(4),
        )
        .await?;
        let expected = variant
            .clone()
            .apply(&expr)?
            .execute::<ArrayRef>(&mut session.create_execution_ctx())?;
        assert_arrays_eq(&actual, &expected, &mut session.create_execution_ctx());

        let requested = recording.requested();
        assert!(
            requested.is_disjoint(&metadata_segs),
            "{label}: must not request metadata segments"
        );
        assert!(
            requested.is_disjoint(&root_value_segs),
            "{label}: must not request root residual value segments"
        );
        assert!(
            requested.is_disjoint(&region_res_data_segs),
            "{label}: must not request region residual data segments"
        );
        assert!(
            requested.is_disjoint(&sibling_segs),
            "{label}: must not request sibling typed segments"
        );
    }
    Ok(())
}

/// Runs a V2 planner-driven scan (`vortex::layout::scan::v2`) over `layout` with `projection` and
/// optional `filter`, concatenating all output batches into a single [`ArrayRef`].
async fn scan_v2_layout(
    session: &VortexSession,
    layout: &LayoutRef,
    segments: Arc<dyn SegmentSource>,
    projection: Expression,
    filter: Option<Expression>,
) -> VortexResult<ArrayRef> {
    use futures_util::TryStreamExt;
    use vortex::io::session::RuntimeSessionExt;
    use vortex::layout::scan::v2::ScanBuilder as V2ScanBuilder;
    use vortex::layout::scan::v2::ScanFile;
    use vortex::layout::scan::v2::SegmentLocation;
    use vortex::scan::execution::driver::ScanDriver;

    let max_id = subtree_segments(layout)?
        .into_iter()
        .map(|id| *id)
        .max()
        .unwrap_or(0);
    let locations: Arc<[SegmentLocation]> = (0..=max_id)
        .map(|id| SegmentLocation {
            offset: u64::from(id) * 16,
            length: 16,
            alignment: vortex::buffer::Alignment::of::<u8>(),
        })
        .collect();
    let file = ScanFile {
        layout: Arc::clone(layout),
        locations,
        segments,
        cache: None,
    };
    let bound_proj = projection.bind(layout.dtype())?;
    let out_dtype = bound_proj.dtype().clone();
    let bound_filter = filter.map(|expr| expr.bind(layout.dtype())).transpose()?;
    let builder = V2ScanBuilder::new(session.clone(), file)
        .with_projection(bound_proj)
        .with_some_filter(bound_filter);
    let batches: Vec<ArrayRef> = ScanDriver::new(session.handle(), 1, true)
        .run(builder)
        .try_collect()
        .await?;
    Ok(ChunkedArray::try_new(batches, out_dtype)?.into_array())
}

/// V2 null-sensitive pruning must account for outer Variant validity: a SQL-null outer Variant row
/// (`validity = [false, true]`) with populated physical `typed_value` children (`["x", "x"]`) must
/// be retained by `variant_get_text(v, 'a') IS NULL` and match an in-memory reference.
#[tokio::test]
async fn test_variant_v2_null_root_with_populated_typed_children_is_not_pruned() -> VortexResult<()>
{
    use vortex::VortexSessionDefault;
    use vortex::array::arrays::PrimitiveArray;
    use vortex::array::arrays::StructArray;
    use vortex::array::builtins::ArrayBuiltins;
    use vortex::array::dtype::FieldNames;
    use vortex::array::validity::Validity;
    use vortex::buffer::ByteBufferMut;
    use vortex::encodings::parquet_variant::ParquetVariantArraySlotsExt;
    use vortex::expr::get_item;
    use vortex::expr::is_not_null;
    use vortex::file::OpenOptionsSessionExt;
    use vortex::file::WriteOptionsSessionExt;
    use vortex::file::WriteStrategyBuilder;
    use vortex::functions::expr::is_null;

    use crate::vortex::edition::initialize;
    use crate::vortex::edition::wyrd_table_strategy;

    let session = VortexSession::default();
    initialize(&session)?;
    let shredding = DataType::Struct(Fields::from(vec![Field::new("a", DataType::Utf8, true)]));
    // Start with 4 valid rows so every physical `typed_value.a.typed_value` entry is non-null
    // (`["x", "x", "y", "z"]`), then replace outer validity with `[false, true, true, true]`.
    let json: ArrowArrayRef = Arc::new(StringArray::from(vec![
        Some(r#"{"a":"x"}"#),
        Some(r#"{"a":"x"}"#),
        Some(r#"{"a":"y"}"#),
        Some(r#"{"a":"z"}"#),
    ]));
    let base_variant = ParquetVariant::from_arrow_variant(
        &shred_variant(&json_to_variant(&json)?, &shredding)?,
        &session.arrow(),
    )?;
    let pv = base_variant
        .as_opt::<ParquetVariant>()
        .ok_or_else(|| vortex_err!("expected ParquetVariant"))?;
    let variant_with_null_root = ParquetVariant::try_new(
        Validity::from_iter([false, true, true, true]),
        pv.metadata().clone(),
        pv.value().cloned(),
        pv.typed_value().cloned(),
    )?
    .into_array();

    let table = StructArray::try_new(
        FieldNames::from(["id", "v"]),
        vec![
            PrimitiveArray::from_iter(0..4_i64).into_array(),
            variant_with_null_root,
        ],
        4,
        Validity::NonNullable,
    )?
    .into_array();

    let strategy = WriteStrategyBuilder::from_session(&session)
        .with_row_block_size(2)
        .with_table_customizer(|table| wyrd_table_strategy(table, &[]))
        .build();
    let mut bytes = ByteBufferMut::empty();
    session
        .write_options()
        .with_strategy(strategy)
        .write(&mut bytes, table.to_array_stream())
        .await?;
    let file = session.open_options().open_buffer(bytes.freeze())?;

    let a_path = VariantGetPath::new(vec![VariantPathStep::Key("a".to_owned())])
        .ok_or_else(|| vortex_err!("path a"))?;
    let a_text = WyrdVariantGet.new_expr(
        WyrdVariantGetOptions::new(a_path, true),
        [get_item("v", root())],
    );

    let mut exec = session.create_execution_ctx();
    for (label, filter) in [
        ("variant_get_text(v, 'a') IS NULL", is_null(a_text.clone())),
        ("variant_get_text(v, 'a') IS NOT NULL", is_not_null(a_text)),
    ] {
        let scan_file = file.scan_file();
        let actual = scan_v2_layout(
            &session,
            &scan_file.layout,
            scan_file.segments,
            get_item("id", root()),
            Some(filter.clone()),
        )
        .await?;

        let matches = table
            .clone()
            .apply(&filter)?
            .fill_null(false)?
            .execute::<Mask>(&mut exec)?;
        let expected: Vec<i64> = (0..4_i64)
            .filter(|&row| matches.value(usize::try_from(row).expect("fits")))
            .collect();
        let expected_arr = PrimitiveArray::from_iter(expected).into_array();
        assert_arrays_eq(&actual, &expected_arr, &mut exec);
        if label.ends_with("IS NULL") {
            assert_eq!(
                actual.len(),
                1,
                "{label}: SQL-null outer Variant row 0 must be retained"
            );
        }
    }
    Ok(())
}

/// V2 (`scan_v2 = true`) direct typed-read lowering: over a `ZonedLayout`-backed `wyrd.variant.v1`
/// column with all-null path-local residuals, evaluating `region = 'us-east-1'`,
/// `region -> IS NOT NULL`, `region -> IS NULL`, `SELECT region`, and `CAST(status AS BIGINT) = 200`
/// reads ONLY the selected `typed_value` leaf (and outer `validity` when nullable), never
/// requesting `metadata`, root `value`, path-local residual `value` data segments, or sibling
/// shredded leaves; and falls back cleanly when a zone has a non-null residual (JSON `null` or
/// type mismatch).
#[tokio::test]
async fn test_all_null_residual_never_requests_metadata_or_residual_segments_v2() -> VortexResult<()>
{
    use vortex::VortexSessionDefault;
    use vortex::array::dtype::DType;
    use vortex::array::dtype::Nullability;
    use vortex::array::dtype::PType;
    use vortex::array::scalar_fn::builtin::operators::CompareOperator;
    use vortex::expr::cast;
    use vortex::expr::compare;
    use vortex::expr::is_not_null;
    use vortex::expr::lit;
    use vortex::functions::expr::is_null;
    use vortex::layout::layouts::zoned::Zoned;
    use vortex::layout::layouts::zoned::writer::ZonedLayoutOptions;
    use vortex::layout::layouts::zoned::writer::ZonedStrategy;

    use super::METADATA_SLOT;
    use crate::vortex::edition::initialize;

    let session = VortexSession::default();
    initialize(&session)?;
    let shredding = DataType::Struct(Fields::from(vec![
        Field::new("region", DataType::Utf8, true),
        Field::new("status", DataType::Int64, true),
        Field::new("sibling", DataType::Utf8, true),
    ]));
    let json: ArrowArrayRef = Arc::new(StringArray::from(vec![
        Some(r#"{"region":"us-east-1","status":200,"sibling":"s0","custom.k":"v0"}"#),
        Some(r#"{"region":"eu-west-1","status":404,"sibling":"s1","custom.k":"v1"}"#),
        Some(r#"{"status":500,"sibling":"s2","custom.k":"v2"}"#),
        None,
    ]));
    let variant = ParquetVariant::from_arrow_variant(
        &shred_variant(&json_to_variant(&json)?, &shredding)?,
        &session.arrow(),
    )?;

    let segments = Arc::new(TestSegments::default());
    let flat: Arc<dyn LayoutStrategy> =
        Arc::new(ChunkedLayoutStrategy::new(FlatLayoutStrategy::default()));
    let zoned: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
        Arc::clone(&flat),
        Arc::clone(&flat),
        ZonedLayoutOptions {
            block_size: std::num::NonZero::new(2).expect("non-zero block size"),
            ..Default::default()
        },
    ));
    let children = TableStrategy::new(Arc::clone(&zoned), zoned);
    let chunked = ChunkedArray::try_new(
        vec![variant.slice(0..2)?, variant.slice(2..4)?],
        variant.dtype().clone(),
    )?
    .into_array();
    let (ptr, eof) = SequenceId::root().split();
    let layout = WyrdVariantStrategy::new(Arc::new(children))
        .write_stream(
            ArrayContext::empty().into(),
            Arc::<TestSegments>::clone(&segments),
            chunked.to_array_stream().sequenced(ptr),
            eof,
            &session,
        )
        .await?;
    let recording = Arc::new(RecordingSegments {
        inner: segments,
        requested: Mutex::new(Vec::new()),
    });

    let metadata_segs = subtree_segments(
        &layout
            .slot(METADATA_SLOT)?
            .ok_or_else(|| vortex_err!("metadata absent"))?,
    )?;
    let root_value_segs = subtree_segments(
        &layout
            .slot(VALUE_SLOT)?
            .ok_or_else(|| vortex_err!("root value absent"))?,
    )?;
    let sibling_segs = typed_segments(&layout, &["sibling"])?;
    let region_node = struct_field(
        &layout
            .slot(TYPED_VALUE_SLOT)?
            .ok_or_else(|| vortex_err!("typed_value absent"))?,
        "region",
    )?;
    let region_res_layout = struct_field(&region_node, "value")?;
    assert!(region_res_layout.is::<Zoned>());
    let region_res_data_segs = subtree_segments(
        &region_res_layout
            .slot(0)?
            .ok_or_else(|| vortex_err!("region residual data child absent"))?,
    )?;

    let region_path = VariantGetPath::new(vec![VariantPathStep::Key("region".to_owned())])
        .ok_or_else(|| vortex_err!("path region"))?;
    let status_path = VariantGetPath::new(vec![VariantPathStep::Key("status".to_owned())])
        .ok_or_else(|| vortex_err!("path status"))?;
    let region_text = WyrdVariantGet.new_expr(
        WyrdVariantGetOptions::new(region_path.clone(), true),
        [root()],
    );
    let region_val =
        WyrdVariantGet.new_expr(WyrdVariantGetOptions::new(region_path, false), [root()]);
    let status_i64 = cast(
        WyrdVariantGet.new_expr(WyrdVariantGetOptions::new(status_path, true), [root()]),
        DType::Primitive(PType::I64, Nullability::Nullable),
    );

    let exprs: [(&str, Expression); 5] = [
        (
            "region = 'us-east-1'",
            compare(CompareOperator::Eq, region_text.clone(), lit("us-east-1")),
        ),
        ("region -> IS NOT NULL", is_not_null(region_val.clone())),
        ("region -> IS NULL", is_null(region_val)),
        ("SELECT region", region_text.clone()),
        (
            "CAST(status AS BIGINT) = 200",
            compare(CompareOperator::Eq, status_i64, lit(200_i64)),
        ),
    ];

    for (label, expr) in exprs {
        recording.clear();
        let actual = scan_v2_layout(
            &session,
            &layout,
            Arc::<RecordingSegments>::clone(&recording) as Arc<dyn SegmentSource>,
            expr.clone(),
            None,
        )
        .await?;
        let expected = variant
            .clone()
            .apply(&expr)?
            .execute::<ArrayRef>(&mut session.create_execution_ctx())?;
        assert_arrays_eq(&actual, &expected, &mut session.create_execution_ctx());

        let requested = recording.requested();
        assert!(
            requested.is_disjoint(&metadata_segs),
            "V2 {label}: must not request metadata segments"
        );
        assert!(
            requested.is_disjoint(&root_value_segs),
            "V2 {label}: must not request root residual value segments"
        );
        assert!(
            requested.is_disjoint(&region_res_data_segs),
            "V2 {label}: must not request region residual data segments"
        );
        assert!(
            requested.is_disjoint(&sibling_segs),
            "V2 {label}: must not request sibling typed segments"
        );
    }

    // Also verify V2 fallback when a path-local residual is non-null (JSON null + type mismatch).
    let mixed_json: ArrowArrayRef = Arc::new(StringArray::from(vec![
        Some(r#"{"region":"us-east-1","status":200,"sibling":"s0"}"#),
        Some(r#"{"region":null,"status":404,"sibling":"s1"}"#),
        Some(r#"{"region":123,"status":500,"sibling":"s2"}"#),
        None,
    ]));
    let mixed_variant = ParquetVariant::from_arrow_variant(
        &shred_variant(&json_to_variant(&mixed_json)?, &shredding)?,
        &session.arrow(),
    )?;
    let mixed_segments = Arc::new(TestSegments::default());
    let flat2: Arc<dyn LayoutStrategy> =
        Arc::new(ChunkedLayoutStrategy::new(FlatLayoutStrategy::default()));
    let zoned2: Arc<dyn LayoutStrategy> = Arc::new(ZonedStrategy::new(
        Arc::clone(&flat2),
        Arc::clone(&flat2),
        ZonedLayoutOptions {
            block_size: std::num::NonZero::new(2).expect("non-zero block size"),
            ..Default::default()
        },
    ));
    let children2 = TableStrategy::new(Arc::clone(&zoned2), zoned2);
    let mixed_chunked = ChunkedArray::try_new(
        vec![mixed_variant.slice(0..2)?, mixed_variant.slice(2..4)?],
        mixed_variant.dtype().clone(),
    )?
    .into_array();
    let (ptr2, eof2) = SequenceId::root().split();
    let mixed_layout = WyrdVariantStrategy::new(Arc::new(children2))
        .write_stream(
            ArrayContext::empty().into(),
            Arc::<TestSegments>::clone(&mixed_segments),
            mixed_chunked.to_array_stream().sequenced(ptr2),
            eof2,
            &session,
        )
        .await?;
    let actual_mixed = scan_v2_layout(
        &session,
        &mixed_layout,
        mixed_segments,
        region_text.clone(),
        None,
    )
    .await?;
    let expected_mixed = mixed_variant
        .clone()
        .apply(&region_text)?
        .execute::<ArrayRef>(&mut session.create_execution_ctx())?;
    assert_arrays_eq(
        &actual_mixed,
        &expected_mixed,
        &mut session.create_execution_ctx(),
    );
    Ok(())
}
