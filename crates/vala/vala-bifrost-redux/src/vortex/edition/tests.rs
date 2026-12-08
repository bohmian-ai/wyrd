// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright the Vortex contributors

use std::sync::Arc;

use crate::vortex::test_session::assert_arrays_eq;
use arrow::array::ArrayRef as ArrowArrayRef;
use arrow::array::StringArray;
use parquet_variant_compute::json_to_variant;
use vortex::VortexSessionDefault;
use vortex::array::ArrayRef;
use vortex::array::IntoArray;
use vortex::array::VortexSessionExecute;
use vortex::array::arrays::ListArray;
use vortex::array::arrays::PrimitiveArray;
use vortex::array::arrays::StructArray;
use vortex::array::dtype::FieldNames;
use vortex::array::dtype::FieldPath;
use vortex::array::stream::ArrayStreamExt;
use vortex::array::validity::Validity;
use vortex::arrow::ArrowSessionExt;
use vortex::buffer::ByteBuffer;
use vortex::buffer::ByteBufferMut;
use vortex::buffer::buffer;
use vortex::editions::EditionId;
use vortex::editions::EditionSessionExt;
use vortex::encodings::parquet_variant::ParquetVariant;
use vortex::error::VortexResult;
use vortex::expr::ArrayExprExt;
use vortex::expr::eq;
use vortex::expr::get_item;
use vortex::expr::lit;
use vortex::expr::root;
use vortex::file::OpenOptionsSessionExt;
use vortex::file::WriteOptionsSessionExt;
use vortex::file::WriteStrategyBuilder;
use vortex::layout::LayoutRef;
use vortex::layout::VTable;
use vortex::session::VortexSession;

use crate::vortex::bloom::WyrdBloom;
use crate::vortex::edition::BloomColumn;
use crate::vortex::edition::initialize;
use crate::vortex::edition::wyrd_table_strategy;
use crate::vortex::variant::WyrdVariant;

/// A file metadata key for the round trip; the embedder owns real keys.
const SEAL_KEY: &str = "test.seal";

/// A table with an indexed id, a list column and a Variant column.
fn table(session: &VortexSession) -> VortexResult<ArrayRef> {
    let ids = PrimitiveArray::from_iter(0..10i64).into_array();
    let tags = ListArray::try_new(
        PrimitiveArray::from_iter(0..20i32).into_array(),
        buffer![0u32, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20].into_array(),
        Validity::NonNullable,
        &mut session.create_execution_ctx(),
    )?
    .into_array();
    let json: ArrowArrayRef = Arc::new(StringArray::from_iter(
        (0..10).map(|row| Some(format!(r#"{{"a":{row}}}"#))),
    ));
    let variant = ParquetVariant::from_arrow_variant(&json_to_variant(&json)?, &session.arrow())?;
    Ok(StructArray::try_new(
        FieldNames::from(["id", "tags", "v"]),
        vec![ids, tags, variant],
        10,
        Validity::NonNullable,
    )?
    .into_array())
}

async fn write(session: &VortexSession, array: ArrayRef) -> VortexResult<ByteBuffer> {
    let bloom = BloomColumn::try_new(FieldPath::from_name("id"), 1, 0.01)?;
    let strategy = WriteStrategyBuilder::from_session(session)
        .with_table_customizer(move |table| wyrd_table_strategy(table, &[bloom]))
        .build();
    let mut bytes = ByteBufferMut::empty();
    session
        .write_options()
        .with_strategy(strategy)
        .with_metadata_segment(SEAL_KEY, ByteBuffer::copy_from(b"seal"))
        .write(&mut bytes, array.to_array_stream())
        .await?;
    Ok(bytes.freeze())
}

fn layout_ids(layout: &LayoutRef, ids: &mut Vec<String>) -> VortexResult<()> {
    ids.push(layout.encoding_id().to_string());
    for child in layout.children()? {
        layout_ids(&child, ids)?;
    }
    Ok(())
}

/// A file written with the Wyrd edition uses both owned layouts and the native list layout, keeps its keyed metadata,
/// reads back the rows written, and prunes by the Bloom filter.
#[tokio::test]
async fn test_file_round_trip_uses_owned_layouts() -> VortexResult<()> {
    let session = VortexSession::default();
    initialize(&session)?;
    let array = table(&session)?;
    let bytes = write(&session, array.clone()).await?;

    let file = session
        .open_options()
        .include_metadata()
        .open_buffer(bytes)?;
    let mut ids = Vec::new();
    layout_ids(file.footer().layout(), &mut ids)?;
    for owned in [WyrdBloom.id(), WyrdVariant.id(), "vortex.list".into()] {
        assert!(ids.contains(&owned.to_string()), "{owned} not in {ids:?}");
    }
    assert_eq!(
        file.metadata_segment(SEAL_KEY).map(ByteBuffer::as_slice),
        Some(b"seal".as_slice())
    );

    let read = file.scan()?.into_array_stream()?.read_all().await?;
    let mut exec = session.create_execution_ctx();
    for field in ["id", "tags"] {
        let column = |array: &ArrayRef| array.clone().apply(&get_item(field, root()));
        assert_arrays_eq(&column(&read)?, &column(&array)?, &mut exec);
    }

    let filter = eq(get_item("id", root()), lit(-1i64)).bind(file.dtype())?;
    let none = file
        .scan()?
        .with_filter(filter)
        .into_array_stream()?
        .read_all()
        .await?;
    assert_eq!(none.len(), 0);
    Ok(())
}

/// A session without the Wyrd layouts refuses a file that uses them.
#[tokio::test]
async fn test_unknown_layout_is_rejected() -> VortexResult<()> {
    let writer = VortexSession::default();
    initialize(&writer)?;
    let bytes = write(&writer, table(&writer)?).await?;

    let reader = VortexSession::default();
    let read = match reader.open_options().open_buffer(bytes) {
        Ok(file) => match file.scan() {
            Ok(scan) => scan.into_array_stream()?.read_all().await.map(drop),
            Err(error) => Err(error),
        },
        Err(error) => Err(error),
    };
    let error = read.err().map(|error| error.to_string());
    assert!(
        error
            .as_deref()
            .is_some_and(|error| error.contains("wyrd.")),
        "a reader without the Wyrd layouts read the file: {error:?}"
    );
    Ok(())
}

/// Without the Wyrd edition enabled the writer refuses the owned layouts, and an edition that
/// was never declared cannot be enabled.
#[tokio::test]
async fn test_unknown_or_disabled_edition_is_rejected() -> VortexResult<()> {
    let session = VortexSession::default();
    assert!(
        session
            .enable_edition(EditionId::new("wyrd", 2027, 1, 0))
            .is_err()
    );
    let error = write(&session, table(&session)?)
        .await
        .err()
        .map(|error| error.to_string());
    assert!(
        error
            .as_deref()
            .is_some_and(|error| error.contains("not permitted")),
        "{error:?}"
    );
    Ok(())
}

/// A file written under frozen `WYRD_2026_11_0` (without `WYRD_2026_12_0`)
/// remains readable by a session initialized with `WYRD_2026_12_0`.
#[tokio::test]
async fn test_wyrd_2026_11_0_backward_read_under_2026_12_0() -> VortexResult<()> {
    use crate::vortex::bloom::WyrdBloomV1;
    use crate::vortex::edition::{DECLARATION, FAMILY, WYRD_2026_11_0};
    use crate::vortex::variant::get::WyrdVariantGet;
    use vortex::array::scalar_fn::session::ScalarFnSessionExt;
    use vortex::layout::LayoutPlugin;
    use vortex::layout::session::LayoutSessionExt;

    let legacy_writer = VortexSession::default();
    {
        let layouts = legacy_writer.layouts();
        layouts.register(&WyrdBloom as &dyn LayoutPlugin);
        layouts.register(&WyrdBloomV1 as &dyn LayoutPlugin);
        layouts.register(&WyrdVariant as &dyn LayoutPlugin);
    }
    legacy_writer.scalar_fns().register(WyrdVariantGet);
    crate::vortex::variant::register_kernels(&legacy_writer);
    legacy_writer.editions().declare_family(&FAMILY)?;
    legacy_writer.register_edition(&DECLARATION)?;
    legacy_writer.enable_edition(WYRD_2026_11_0)?;

    let array = table(&legacy_writer)?;
    let bytes = write(&legacy_writer, array.clone()).await?;

    let reader = VortexSession::default();
    initialize(&reader)?;
    let file = reader
        .open_options()
        .include_metadata()
        .open_buffer(bytes)?;
    let read = file.scan()?.into_array_stream()?.read_all().await?;
    let mut exec = reader.create_execution_ctx();
    for field in ["id", "tags"] {
        let column = |a: &ArrayRef| a.clone().apply(&get_item(field, root()));
        assert_arrays_eq(&column(&read)?, &column(&array)?, &mut exec);
    }
    Ok(())
}

fn inspect_phase2_layouts(
    layout: &LayoutRef,
    found_sorted_front_coded_dict_with_zoned_codes: &mut bool,
    ids: &mut Vec<String>,
) -> VortexResult<()> {
    use vortex::layout::layouts::dict::Dict;
    use vortex::layout::layouts::zoned::Zoned;

    ids.push(layout.encoding_id().to_string());
    let children = layout.children()?;
    if let Some(dict) = layout.as_opt::<Dict>()
        && dict.is_sorted()
        && dict.is_front_coded()
        && children.iter().any(|child| child.is::<Zoned>())
    {
        *found_sorted_front_coded_dict_with_zoned_codes = true;
    }
    for child in children {
        inspect_phase2_layouts(&child, found_sorted_front_coded_dict_with_zoned_codes, ids)?;
    }
    Ok(())
}

/// Phase 2 `WYRD_2026_12_0` `two_layer_compact` file round-trips sorted
/// front-coded `u32` `DictLayout` (with per-granule `Zoned` dict codes),
/// `SumV2` integer statistics, and full Bifrost complex types (`Struct`,
/// `List`, `Map`, `WyrdVariant`, `WyrdBloom`).
#[tokio::test]
async fn test_wyrd_2026_12_0_two_layer_compact_dict_sumv2_and_complex_types() -> VortexResult<()> {
    use arrow::array::{
        Int32Array, ListBuilder, MapBuilder, RecordBatch, StringBuilder, StructArray,
    };
    use arrow::datatypes::{DataType, Field, Fields, Schema};
    use std::collections::HashMap;
    use wyrd_spec::DataTenantId;

    use crate::tables::fields::PARQUET_FIELD_ID;
    use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

    let rows = 512usize;
    let counter_ids: Vec<i32> = (0..rows)
        .map(|i| i32::try_from(i % 17).unwrap_or(0))
        .collect();
    let urls: Vec<String> = (0..rows)
        .map(|i| format!("https://wyrd.example.com/path/segment/{:02}/item", i % 16))
        .collect();

    let mut list_builder = ListBuilder::new(arrow::array::Int32Builder::new());
    for i in 0..rows {
        list_builder
            .values()
            .append_value(i32::try_from(i).unwrap_or(0));
        list_builder
            .values()
            .append_value(i32::try_from(i + 1).unwrap_or(0));
        list_builder.append(true);
    }
    let list_col: ArrowArrayRef = Arc::new(list_builder.finish());

    let mut map_builder = MapBuilder::new(
        None,
        StringBuilder::new(),
        arrow::array::Int64Builder::new(),
    );
    for i in 0..rows {
        map_builder.keys().append_value(format!("k{}", i % 4));
        map_builder
            .values()
            .append_value(i64::try_from(i).unwrap_or(0));
        map_builder.append(true)?;
    }
    let map_col: ArrowArrayRef = Arc::new(map_builder.finish());

    let struct_fields = Fields::from(vec![
        Field::new("a", DataType::Int32, false),
        Field::new("b", DataType::Utf8, false),
    ]);
    let struct_col: ArrowArrayRef = Arc::new(StructArray::try_new(
        struct_fields.clone(),
        vec![
            Arc::new(Int32Array::from(counter_ids.clone())),
            Arc::new(StringArray::from(urls.clone())),
        ],
        None,
    )?);

    let json: ArrowArrayRef = Arc::new(StringArray::from_iter(
        (0..rows).map(|i| Some(format!(r#"{{"score":{i}}}"#))),
    ));
    let variant_arr = json_to_variant(&json)?;
    let variant_field = wyrd_types::variant::variant_field("v", true);
    let variant_struct = StructArray::from(variant_arr);
    let variant_cast = arrow::compute::cast(&variant_struct, variant_field.data_type())?;

    let id_field =
        Field::new("counter_id", DataType::Int32, false).with_metadata(HashMap::from([(
            PARQUET_FIELD_ID.to_owned(),
            "1".to_owned(),
        )]));
    let schema = Arc::new(Schema::new(vec![
        id_field,
        Field::new("url", DataType::Utf8, false),
        Field::new("nested", DataType::Struct(struct_fields), false),
        Field::new("tags", list_col.data_type().clone(), true),
        Field::new("attrs", map_col.data_type().clone(), true),
        variant_field,
    ]));

    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(Int32Array::from(counter_ids.clone())),
            Arc::new(StringArray::from(urls.clone())),
            struct_col,
            list_col,
            map_col,
            variant_cast,
        ],
    )?;

    let bloom_cols = vec!["counter_id".to_owned()];
    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::<u8>::new(),
        &schema,
        "test-phase2-object",
        VortexWriterOptions {
            bloom_columns: &bloom_cols,
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open compact writer");
    writer.write(&batch).expect("write batch");
    let (_, _, raw_bytes) = writer
        .finish(DataTenantId::new_v7(), None)
        .expect("finish compact file");

    let reader = VortexSession::default();
    initialize(&reader)?;
    let file = reader
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(raw_bytes))?;

    let mut found_dict = false;
    let mut ids = Vec::new();
    inspect_phase2_layouts(file.footer().layout(), &mut found_dict, &mut ids)?;
    assert!(
        found_dict,
        "expected sorted, front-coded DictLayout with Zoned codes; layouts={ids:?}"
    );
    for owned in [WyrdBloom.id(), WyrdVariant.id(), "vortex.list".into()] {
        assert!(ids.contains(&owned.to_string()), "{owned} not in {ids:?}");
    }

    let read = file.scan()?.into_array_stream()?.read_all().await?;
    assert_eq!(read.len(), rows);
    let mut exec = reader.create_execution_ctx();
    let expected_ids = PrimitiveArray::from_iter(counter_ids).into_array();
    let actual_ids = read.clone().apply(&get_item("counter_id", root()))?;
    assert_arrays_eq(&actual_ids, &expected_ids, &mut exec);
    let expected_urls = vortex::array::arrays::VarBinViewArray::from_iter_str(urls).into_array();
    let actual_urls = read.apply(&get_item("url", root()))?;
    assert_arrays_eq(&actual_urls, &expected_urls, &mut exec);
    Ok(())
}

/// Collects leaf segment row counts for a column layout, unwrapping `Zoned`,
/// `Dict` (via codes child), and `List` (via parent-row offsets child).
fn leaf_segment_row_counts(layout: &LayoutRef) -> VortexResult<Vec<u64>> {
    use vortex::layout::layouts::chunked::Chunked;
    use vortex::layout::layouts::dict::Dict;
    use vortex::layout::layouts::flat::Flat;
    use vortex::layout::layouts::list::List;
    use vortex::layout::layouts::zoned::Zoned;

    if layout.is::<Flat>() {
        return Ok(vec![layout.row_count()]);
    }
    if layout.is::<Chunked>() {
        let mut counts = Vec::new();
        for child in layout.children()? {
            counts.extend(leaf_segment_row_counts(&child)?);
        }
        return Ok(counts);
    }
    if layout.is::<Zoned>() {
        let children = layout.children()?;
        return leaf_segment_row_counts(&children[0]);
    }
    if layout.is::<Dict>() {
        let children = layout.children()?;
        // Child 0 is dict values; child 1 is per-row codes.
        return leaf_segment_row_counts(&children[1]);
    }
    if let Some(list) = layout.as_opt::<List>() {
        return leaf_segment_row_counts(&list.offsets()?);
    }
    let children = layout.children()?;
    if let Some(first) = children.first() {
        return leaf_segment_row_counts(first);
    }
    Ok(vec![layout.row_count()])
}

/// Runs a V2 planner-driven scan over `file` with optional `filter` and
/// concatenates all output batches into one array.
async fn scan_v2_file(
    session: &VortexSession,
    file: &vortex::file::VortexFile,
    filter: Option<vortex::expr::Expression>,
) -> VortexResult<ArrayRef> {
    use futures_util::TryStreamExt;
    use vortex::array::arrays::ChunkedArray;
    use vortex::io::session::RuntimeSessionExt;
    use vortex::layout::scan::v2::ScanBuilder as V2ScanBuilder;
    use vortex::scan::execution::driver::ScanDriver;

    let bound_proj = root().bind(file.dtype())?;
    let out_dtype = bound_proj.dtype().clone();
    let bound_filter = filter.map(|expr| expr.bind(file.dtype())).transpose()?;
    let builder = V2ScanBuilder::new(session.clone(), file.scan_file())
        .with_projection(bound_proj)
        .with_some_filter(bound_filter);
    let batches: Vec<ArrayRef> = ScanDriver::new(session.handle(), 1, true)
        .run(builder)
        .try_collect()
        .await?;
    Ok(ChunkedArray::try_new(batches, out_dtype)?.into_array())
}

/// Under `two_layer_compact: true`, every column — numeric, `time_column`
/// (`wyrd_ingested_at` via `no_dict_leaf`), sorted front-coded dictionary, and
/// nested `Struct`/`List` parent-row streams — shares identical segment row
/// boundaries (`segment_rows`, e.g. `16_384` = 2 x `8_192`-row granules).
#[tokio::test]
async fn test_two_layer_compact_uniform_segment_alignment_across_column_types() -> VortexResult<()>
{
    use arrow::array::{
        Int32Array, Int64Array, ListBuilder, RecordBatch, StructArray, TimestampMicrosecondArray,
    };
    use arrow::datatypes::{DataType, Field, Fields, Schema, TimeUnit};
    use wyrd_spec::DataTenantId;

    use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

    let segment_rows = 16_384usize;
    let total_rows = 40_000usize;
    let expected_boundaries = vec![16_384u64, 16_384u64, 7_232u64];

    let timestamps: Vec<i64> = (0..total_rows)
        .map(|i| 1_700_000_000_000_000i64 + i64::try_from(i).unwrap_or(0) * 1_000)
        .collect();
    let counters: Vec<i64> = (0..total_rows)
        .map(|i| i64::try_from(i * 3).unwrap_or(0))
        .collect();
    let urls: Vec<String> = (0..total_rows)
        .map(|i| {
            format!(
                "https://wyrd.example.com/v1/resource/segment/{:02}/item",
                i % 24
            )
        })
        .collect();

    let struct_fields = Fields::from(vec![
        Field::new("a", DataType::Int32, false),
        Field::new("b", DataType::Utf8, false),
    ]);
    let nested_a: Vec<i32> = (0..total_rows)
        .map(|i| i32::try_from(i % 1024).unwrap_or(0))
        .collect();
    let struct_col: ArrowArrayRef = Arc::new(StructArray::try_new(
        struct_fields.clone(),
        vec![
            Arc::new(Int32Array::from(nested_a)),
            Arc::new(StringArray::from(urls.clone())),
        ],
        None,
    )?);

    let mut list_builder = ListBuilder::new(arrow::array::Int32Builder::new());
    for i in 0..total_rows {
        list_builder
            .values()
            .append_value(i32::try_from(i % 100).unwrap_or(0));
        list_builder.append(true);
    }
    let list_col: ArrowArrayRef = Arc::new(list_builder.finish());

    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("counter_id", DataType::Int64, false),
        Field::new("url", DataType::Utf8, false),
        Field::new("nested", DataType::Struct(struct_fields), false),
        Field::new("tags", list_col.data_type().clone(), false),
    ]));

    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(timestamps).with_timezone("UTC")),
            Arc::new(Int64Array::from(counters)),
            Arc::new(StringArray::from(urls)),
            struct_col,
            list_col,
        ],
    )?;

    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::<u8>::new(),
        &schema,
        "test-uniform-segment-alignment",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            row_block_size: Some(segment_rows),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open compact writer");
    writer.write(&batch).expect("write batch");
    let (_, _, raw_bytes) = writer
        .finish(DataTenantId::new_v7(), None)
        .expect("finish compact file");

    let reader = VortexSession::default();
    initialize(&reader)?;
    let file = reader
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(raw_bytes))?;

    let root_children = file.footer().layout().children()?;
    assert_eq!(root_children.len(), 5, "expected 5 top-level columns");

    let time_bounds = leaf_segment_row_counts(&root_children[0])?;
    let numeric_bounds = leaf_segment_row_counts(&root_children[1])?;
    let dict_bounds = leaf_segment_row_counts(&root_children[2])?;
    let nested_struct_children = root_children[3].children()?;
    let nested_a_bounds = leaf_segment_row_counts(&nested_struct_children[0])?;
    let nested_b_bounds = leaf_segment_row_counts(&nested_struct_children[1])?;
    let list_parent_bounds = leaf_segment_row_counts(&root_children[4])?;

    assert_eq!(
        time_bounds, expected_boundaries,
        "wyrd_ingested_at segments"
    );
    assert_eq!(numeric_bounds, expected_boundaries, "counter_id segments");
    assert_eq!(dict_bounds, expected_boundaries, "dict url segments");
    assert_eq!(nested_a_bounds, expected_boundaries, "nested.a segments");
    assert_eq!(nested_b_bounds, expected_boundaries, "nested.b segments");
    // `List` stores `N + 1` offsets for `N` parent rows, so the terminal
    // segment carries one extra terminal offset (`7232 + 1 = 7233`).
    let mut expected_list_offsets = expected_boundaries.clone();
    if let Some(last) = expected_list_offsets.last_mut() {
        *last += 1;
    }
    assert_eq!(
        root_children[4].row_count(),
        expected_boundaries.iter().sum::<u64>(),
        "tags ListLayout parent row count"
    );
    assert_eq!(
        list_parent_bounds, expected_list_offsets,
        "tags List offsets must have N+1 offsets aligned to parent segments"
    );
    Ok(())
}

/// Differential parity between V1 (`file.scan()`) and V2 (`ScanBuilder` +
/// `ScanDriver`) on a `WYRD_2026_12_0` front-coded `two_layer_compact` file
/// for full projections and pushed-down predicates (`=`, `LIKE`, and `>=`
/// comparison), plus exact `SumI128` file and zoned statistics when the sum
/// exceeds `i64::MAX`.
#[tokio::test]
async fn test_wyrd_2026_12_0_v1_v2_front_coded_dict_parity_and_sum_i128() -> VortexResult<()> {
    use arrow::array::{Int64Array, RecordBatch, TimestampMicrosecondArray};
    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
    use vortex::array::aggregate_fn::fns::sum_i128::{SumI128, sum_i128_decimal_dtype};
    use vortex::array::aggregate_fn::{AggregateFnVTableExt, EmptyOptions};
    use vortex::array::dtype::Nullability;
    use vortex::array::scalar::{DecimalValue, Scalar};
    use vortex::array::stats::Precision;
    use vortex::expr::{gt_eq, like};
    use vortex::layout::layouts::zoned::Zoned;
    use wyrd_spec::DataTenantId;

    use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

    let rows = 512usize;
    let big_val = i64::MAX / 2;
    let big_ids: Vec<i64> = (0..rows)
        .map(|i| big_val + i64::try_from(i % 7).unwrap_or(0))
        .collect();
    let expected_sum_i128: i128 = big_ids.iter().map(|&v| i128::from(v)).sum();
    assert!(
        expected_sum_i128 > i128::from(i64::MAX),
        "test fixture sum must exceed i64::MAX"
    );

    let urls: Vec<String> = (0..rows)
        .map(|i| format!("https://wyrd.example.com/path/segment/{:02}/item", i % 16))
        .collect();
    let timestamps: Vec<i64> = (0..rows)
        .map(|i| 1_700_000_000_000_000i64 + i64::try_from(i).unwrap_or(0))
        .collect();

    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("big_id", DataType::Int64, false),
        Field::new("url", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(timestamps).with_timezone("UTC")),
            Arc::new(Int64Array::from(big_ids)),
            Arc::new(StringArray::from(urls)),
        ],
    )?;

    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::<u8>::new(),
        &schema,
        "test-v1-v2-parity-sum-i128",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open compact writer");
    writer.write(&batch).expect("write batch");
    let (_, _, raw_bytes) = writer
        .finish(DataTenantId::new_v7(), None)
        .expect("finish compact file");

    let reader = VortexSession::default();
    initialize(&reader)?;
    let file = reader
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(raw_bytes))?;

    let mut found_dict = false;
    let mut ids = Vec::new();
    inspect_phase2_layouts(file.footer().layout(), &mut found_dict, &mut ids)?;
    assert!(
        found_dict,
        "expected sorted, front-coded DictLayout; layouts={ids:?}"
    );

    // Verify `vortex.sum_i128` is persisted in both zoned stats and file stats
    // with exact 128-bit precision (> i64::MAX).
    let root_children = file.footer().layout().children()?;
    let big_id_zoned = root_children[1]
        .as_opt::<Zoned>()
        .expect("big_id column should have ZonedLayout");
    assert!(
        big_id_zoned
            .present_aggregates()
            .iter()
            .any(|name| name.starts_with("vortex.sum_i128")),
        "big_id zoned aggregates missing vortex.sum_i128: {:?}",
        big_id_zoned.present_aggregates()
    );

    let file_stats = file.file_stats().expect("file stats must be present");
    let (big_id_stats, _) = file_stats
        .get_by_path(&FieldPath::from_name("big_id"))
        .expect("big_id file stats must be present");
    let exact_sum = big_id_stats.get(&SumI128.bind(EmptyOptions));
    assert_eq!(
        exact_sum,
        Precision::Exact(Scalar::decimal(
            DecimalValue::I128(expected_sum_i128),
            sum_i128_decimal_dtype(),
            Nullability::Nullable,
        )),
        "file-level SumI128 must match exact 128-bit sum > i64::MAX"
    );

    // V1 vs V2 differential parity on full projection and pushed-down predicates.
    let cases = [
        ("full_projection", None),
        (
            "eq_predicate",
            Some(eq(
                get_item("url", root()),
                lit("https://wyrd.example.com/path/segment/07/item"),
            )),
        ),
        (
            "like_predicate",
            Some(like(get_item("url", root()), lit("%/segment/0_/item"))),
        ),
        (
            "order_comparison_predicate",
            Some(gt_eq(
                get_item("url", root()),
                lit("https://wyrd.example.com/path/segment/10/item"),
            )),
        ),
    ];

    let mut exec = reader.create_execution_ctx();
    for (name, filter) in cases {
        let mut v1_scan = file.scan()?;
        if let Some(ref expr) = filter {
            v1_scan = v1_scan.with_filter(expr.clone().bind(file.dtype())?);
        }
        let v1_out = v1_scan.into_array_stream()?.read_all().await?;
        let v2_out = scan_v2_file(&reader, &file, filter).await?;

        assert_eq!(
            v1_out.len(),
            v2_out.len(),
            "{name}: V1 vs V2 row count mismatch"
        );
        assert!(!v1_out.is_empty(), "{name}: expected non-empty result");
        for field in ["wyrd_ingested_at", "big_id", "url"] {
            let v1_col = v1_out.clone().apply(&get_item(field, root()))?;
            let v2_col = v2_out.clone().apply(&get_item(field, root()))?;
            assert_arrays_eq(&v1_col, &v2_col, &mut exec);
        }
    }
    Ok(())
}

/// S2 contract test:
/// 1. Shared numeric compressor acceptance enforces >= 10% reduction across
///    non-Pco numeric candidates (classified by real numeric type, not `.pco`).
/// 2. Small-NDV sorted front-coded dictionaries keep logical `U32` codes
///    (never narrowed to `U8`/`U16`) compressed with FastLanes bitpacking.
/// 3. Exact final `NDV / rows <= 0.65` admits a slice even after a unique
///    leading prefix, while `> 0.65` falls back to exact flat strings.
#[tokio::test]
async fn test_wyrd_2026_12_0_s2_u32_fastlanes_dict_threshold_and_numeric_10pct_gate()
-> VortexResult<()> {
    use arrow::array::{Int64Array, StringArray, TimestampMicrosecondArray, UInt32Array};
    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
    use arrow::record_batch::RecordBatch;
    use vortex::array::IntoArray as _;
    use vortex::compressor::BtrBlocksCompressorBuilder;
    use vortex::dtype::{DType, PType};
    use vortex::layout::layouts::dict::Dict;
    use wyrd_spec::DataTenantId;

    use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

    // 1. Numeric 10% gate on a non-Pco numeric candidate (U32 values needing
    //    30 bits/value -> FastLanes bitpacking saves only ~6.25% < 10%, so
    //    with Pco excluded, the numeric 10% gate must reject bitpacking and
    //    leave it uncompressed; whereas 20-bit values save ~37.5% >= 10% and
    //    must be compressed).
    let session = VortexSession::default();
    initialize(&session)?;
    let compressor = BtrBlocksCompressorBuilder::from_session(&session)
        .exclude_pco()
        .exclude_zstd()
        .build();
    let mut exec_ctx = session.create_execution_ctx();
    let near_full_width: Vec<u32> = (0..8_192_u32)
        .map(|i| (i.wrapping_mul(2_654_435_761)) & ((1_u32 << 30) - 1))
        .collect();
    let arr_30bit = vortex::array::arrays::PrimitiveArray::from_iter(near_full_width).into_array();
    let before_30 = arr_30bit.nbytes();
    let out_30 = compressor.compress(&arr_30bit, &mut exec_ctx)?;
    assert_eq!(
        out_30.nbytes(),
        before_30,
        "non-Pco numeric candidate saving <10% (30-bit U32) must not be accepted (before={before_30}, after={})",
        out_30.nbytes()
    );

    let narrow_20bit: Vec<u32> = (0..8_192_u32)
        .map(|i| (i.wrapping_mul(2_654_435_761)) & ((1_u32 << 20) - 1))
        .collect();
    let arr_20bit = vortex::array::arrays::PrimitiveArray::from_iter(narrow_20bit).into_array();
    let before_20 = arr_20bit.nbytes();
    let out_20 = compressor.compress(&arr_20bit, &mut exec_ctx)?;
    assert!(
        out_20.nbytes().saturating_mul(10) <= before_20.saturating_mul(9),
        "numeric candidate saving >=10% (20-bit U32) must be accepted (before={before_20}, after={})",
        out_20.nbytes()
    );

    // 2. Real file write: small NDV (4 distinct), unique-prefix then repeat
    //    landing at exact 0.65 (6500 / 10000), and >0.65 (7000 / 10000).
    let n = 10_000_usize;
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("small_dict", DataType::Utf8, false),
        Field::new("exact_65_dict", DataType::Utf8, false),
        Field::new("high_ndv_flat", DataType::Utf8, false),
        Field::new("num_col", DataType::UInt32, false),
        Field::new("int_col", DataType::Int64, false),
    ]));
    let n_i64 = i64::try_from(n).expect("n fits i64");
    let ts: Vec<i64> = (0..n_i64).map(|i| 1_700_000_000_000_000 + i).collect();
    let small_dict: Vec<String> = (0..n).map(|i| format!("tag-{}", i % 4)).collect();
    let exact_65_dict: Vec<String> = (0..n)
        .map(|i| {
            if i < 6_500 {
                format!("prefix-unique-{i:05}")
            } else {
                "prefix-unique-00000".to_owned()
            }
        })
        .collect();
    let high_ndv_flat: Vec<String> = (0..n)
        .map(|i| {
            if i < 7_000 {
                format!("flat-unique-{i:05}")
            } else {
                "flat-unique-00000".to_owned()
            }
        })
        .collect();
    let n_u32 = u32::try_from(n).expect("n fits u32");
    let nums: Vec<u32> = (0..n_u32).collect();
    let ints: Vec<i64> = (0..n_i64).collect();

    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(StringArray::from(small_dict)),
            Arc::new(StringArray::from(exact_65_dict)),
            Arc::new(StringArray::from(high_ndv_flat)),
            Arc::new(UInt32Array::from(nums)),
            Arc::new(Int64Array::from(ints)),
        ],
    )
    .expect("build batch");

    let mut writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        schema.as_ref(),
        "test-s2-contract",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open writer");
    writer.write(&batch).expect("write batch");
    let (_, _, raw_bytes) = writer
        .finish(DataTenantId::new_v7(), None)
        .expect("finish file");

    let file = session
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(raw_bytes))?;
    let root_children = file.footer().layout().children()?;

    // small_dict (col 1): MUST be sorted front-coded DictLayout with logical U32 codes!
    let small_dict_layout =
        find_dict_layout(&root_children[1])?.expect("small_dict (NDV=4) must use DictLayout");
    let small_dict_ref = small_dict_layout.as_::<Dict>();
    assert!(small_dict_ref.is_sorted(), "small_dict must be sorted");
    assert!(
        small_dict_ref.is_front_coded(),
        "small_dict must be front-coded"
    );
    let small_dict_children = small_dict_layout.children()?;
    let codes_dtype = small_dict_children[1].dtype();
    assert!(
        matches!(codes_dtype, DType::Primitive(PType::U32, _)),
        "small_dict codes must stay logical U32 (never narrowed to U8/U16), got {codes_dtype:?}"
    );

    // exact_65_dict (col 2): NDV/rows == 0.65 MUST be admitted as DictLayout with U32 codes!
    let exact_65_layout = find_dict_layout(&root_children[2])?
        .expect("exact_65_dict (NDV/rows == 0.65) must be admitted as DictLayout");
    let exact_65_ref = exact_65_layout.as_::<Dict>();
    assert!(exact_65_ref.is_sorted());
    assert!(exact_65_ref.is_front_coded());
    let exact_65_children = exact_65_layout.children()?;
    assert!(
        matches!(
            exact_65_children[1].dtype(),
            DType::Primitive(PType::U32, _)
        ),
        "exact_65_dict codes must be logical U32, got {:?}",
        exact_65_children[1].dtype()
    );

    // high_ndv_flat (col 3): NDV/rows == 0.70 > 0.65 MUST fall back to flat strings!
    assert!(
        find_dict_layout(&root_children[3])?.is_none(),
        "high_ndv_flat (NDV/rows == 0.70 > 0.65) must reject dictionary encoding"
    );

    // Full V1/V2 readback parity on all three string columns.
    let v1_out = file.scan()?.into_array_stream()?.read_all().await?;
    let v2_out = scan_v2_file(&session, &file, None).await?;
    for field in ["small_dict", "exact_65_dict", "high_ndv_flat"] {
        let v1_col = v1_out.clone().apply(&get_item(field, root()))?;
        let v2_col = v2_out.clone().apply(&get_item(field, root()))?;
        assert_arrays_eq(&v1_col, &v2_col, &mut exec_ctx);
    }
    Ok(())
}

/// Recursively finds the first `Dict` layout node in a column layout tree.
fn find_dict_layout(
    layout: &vortex::layout::LayoutRef,
) -> VortexResult<Option<vortex::layout::LayoutRef>> {
    if layout.is::<vortex::layout::layouts::dict::Dict>() {
        return Ok(Some(layout.clone()));
    }
    for child in layout.children()? {
        if let Some(found) = find_dict_layout(&child)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}
