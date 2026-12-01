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
