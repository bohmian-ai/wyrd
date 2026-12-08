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

/// Inspects every persisted data [`vortex::layout::layouts::flat::FlatLayout`]
/// leaf under `layout` (skipping `Zoned` stats-table children), unwrapping any
/// disk-only Zstd-3 segment wrapper to recover the Layer-1 serialized array and
/// `(raw_segment_bytes, zstd_uncompressed_len)`.
///
/// # Errors
///
/// Returns an error if layout traversal, segment I/O, Zstd unwrapping, or
/// array deserialization fails.
async fn collect_persisted_flat_leaves(
    file: &vortex::file::VortexFile,
    layout: &LayoutRef,
) -> VortexResult<Vec<(ArrayRef, usize, Option<u64>)>> {
    use vortex::array::serde::SerializedArray;
    use vortex::layout::layouts::flat::{Flat, unwrap_flat_segment};
    use vortex::layout::layouts::zoned::Zoned;

    /// Collects data `Flat` child layouts while skipping `Zoned` stats tables.
    ///
    /// # Errors
    ///
    /// Returns an error if reading layout children from the footer fails.
    fn collect_data_flats(layout: &LayoutRef, flats: &mut Vec<LayoutRef>) -> VortexResult<()> {
        if layout.is::<Flat>() {
            flats.push(layout.clone());
            return Ok(());
        }
        let children = layout.children()?;
        if layout.is::<Zoned>() {
            if let Some(data_child) = children.first() {
                collect_data_flats(data_child, flats)?;
            }
            return Ok(());
        }
        for child in children {
            collect_data_flats(&child, flats)?;
        }
        Ok(())
    }

    let mut flats = Vec::new();
    collect_data_flats(layout, &mut flats)?;
    let mut out = Vec::with_capacity(flats.len());
    for node in flats {
        let flat = node.as_::<Flat>();
        let raw_segment = file.segment_source().request(flat.segment_id()).await?;
        let disk_len = raw_segment.len();
        let zstd_len = flat.zstd_uncompressed_len();
        let layer1_segment = if let Some(raw_len) = zstd_len {
            unwrap_flat_segment(raw_segment, raw_len, file.session())?
        } else {
            raw_segment
        };
        let parts = if let Some(array_tree) = flat.array_tree().cloned() {
            SerializedArray::from_flatbuffer_and_segment(array_tree, layer1_segment)?
        } else {
            SerializedArray::try_from(layer1_segment)?
        };
        let array = parts.decode(
            flat.dtype(),
            usize::try_from(flat.row_count()).expect("row count fits usize"),
            flat.array_ctx(),
            file.session(),
        )?;
        out.push((array, disk_len, zstd_len));
    }
    Ok(out)
}

/// Recursively finds the first `List` layout node in a column layout tree.
///
/// # Errors
///
/// Returns an error if reading layout children from the file footer fails.
fn find_list_layout(layout: &LayoutRef) -> VortexResult<Option<LayoutRef>> {
    if layout.is::<vortex::layout::layouts::list::List>() {
        return Ok(Some(layout.clone()));
    }
    for child in layout.children()? {
        if let Some(found) = find_list_layout(&child)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// Phase 2 `WYRD_2026_12_0` `two_layer_compact` file round-trips sorted
/// front-coded `u32` `DictLayout` (with per-granule `Zoned` dict codes),
/// `SumV2` integer statistics, and full Bifrost complex types (`Struct`,
/// `List`, `Map`, `WyrdVariant`, `WyrdBloom`), including empty/null children
/// and full plus partial granules.
///
/// # Errors
///
/// Returns an error if batch construction, Arrow/Vortex conversion, file open,
/// layout inspection, or scan execution fails.
#[tokio::test]
async fn test_wyrd_2026_12_0_two_layer_compact_dict_sumv2_and_complex_types() -> VortexResult<()> {
    use arrow::array::{
        Int32Array, ListBuilder, MapBuilder, RecordBatch, StringBuilder, StructArray,
    };
    use arrow::datatypes::{DataType, Field, Fields, Schema};
    use std::collections::HashMap;
    use vortex::array::arrays::listview::ListViewArraySlotsExt;
    use vortex::array::arrays::map::MapArraySlotsExt;
    use vortex::layout::layouts::list::List;
    use wyrd_spec::DataTenantId;

    use crate::tables::fields::PARQUET_FIELD_ID;
    use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

    // 17,000 rows with `row_block_size: Some(16_384)` produces 2 full 8,192-row
    // granules + 1 partial 616-row granule (1 full 16,384-row segment + 1
    // partial 616-row segment).
    let rows = 17_000usize;
    let counter_ids: Vec<i32> = (0..rows)
        .map(|i| i32::try_from(i % 17).unwrap_or(0))
        .collect();
    let urls: Vec<String> = (0..rows)
        .map(|i| format!("https://wyrd.example.com/path/segment/{:02}/item", i % 16))
        .collect();

    let mut list_builder = ListBuilder::new(arrow::array::Int32Builder::new());
    let mut expected_list_offsets: Vec<i32> = Vec::with_capacity(rows + 1);
    expected_list_offsets.push(0);
    let mut total_list_elems: i32 = 0;
    for i in 0..rows {
        match i % 5 {
            0 => {
                // Null list row
                list_builder.append(false);
            }
            1 => {
                // Empty list row `[]`
                list_builder.append(true);
            }
            2 => {
                // List containing a null element and a value
                list_builder.values().append_null();
                list_builder
                    .values()
                    .append_value(i32::try_from(i).unwrap_or(0));
                list_builder.append(true);
                total_list_elems += 2;
            }
            _ => {
                list_builder
                    .values()
                    .append_value(i32::try_from(i).unwrap_or(0));
                list_builder
                    .values()
                    .append_value(i32::try_from(i + 1).unwrap_or(0));
                list_builder.append(true);
                total_list_elems += 2;
            }
        }
        expected_list_offsets.push(total_list_elems);
    }
    let list_col: ArrowArrayRef = Arc::new(list_builder.finish());

    let mut map_builder = MapBuilder::new(
        None,
        StringBuilder::new(),
        arrow::array::Int64Builder::new(),
    );
    let mut expected_map_offsets: Vec<i32> = Vec::with_capacity(rows + 1);
    expected_map_offsets.push(0);
    let mut total_map_entries: i32 = 0;
    for i in 0..rows {
        match i % 6 {
            0 => {
                // Null map row
                map_builder.append(false)?;
            }
            1 => {
                // Empty map row `{}`
                map_builder.append(true)?;
            }
            2 => {
                // Map with empty key and null value
                map_builder.keys().append_value("");
                map_builder.values().append_null();
                map_builder.append(true)?;
                total_map_entries += 1;
            }
            _ => {
                map_builder.keys().append_value(format!("k{}", i % 4));
                map_builder
                    .values()
                    .append_value(i64::try_from(i).unwrap_or(0));
                map_builder.keys().append_value(format!("k{}_2", i % 4));
                map_builder
                    .values()
                    .append_value(i64::try_from(i * 2).unwrap_or(0));
                map_builder.append(true)?;
                total_map_entries += 2;
            }
        }
        expected_map_offsets.push(total_map_entries);
    }
    let map_col: ArrowArrayRef = Arc::new(map_builder.finish());

    let struct_fields = Fields::from(vec![
        Field::new("a", DataType::Int32, true),
        Field::new("b", DataType::Utf8, true),
    ]);
    let nested_a: Vec<Option<i32>> = (0..rows)
        .map(|i| (i % 7 != 0).then(|| i32::try_from(i % 17).unwrap_or(0)))
        .collect();
    let nested_b: Vec<Option<&str>> = (0..rows)
        .map(|i| match i % 5 {
            0 => None,
            1 => Some(""),
            _ => Some(urls[i].as_str()),
        })
        .collect();
    let struct_col: ArrowArrayRef = Arc::new(StructArray::try_new(
        struct_fields.clone(),
        vec![
            Arc::new(Int32Array::from(nested_a)),
            Arc::new(StringArray::from(nested_b)),
        ],
        None,
    )?);

    let json_strings: Vec<Option<String>> = (0..rows)
        .map(|i| match i % 8 {
            0 => None,
            1 => Some("{}".to_owned()),
            _ => Some(format!(r#"{{"score":{i}}}"#)),
        })
        .collect();
    let json: ArrowArrayRef = Arc::new(StringArray::from_iter(json_strings));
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
            Arc::new(Int32Array::from(counter_ids)),
            Arc::new(StringArray::from(urls)),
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
            row_block_size: Some(16_384),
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

    // Verify List layout geometry: N+1 offsets across full + partial segments,
    // terminal offset matching element count, and child element range.
    let root_children = file.footer().layout().children()?;
    let tags_list_node =
        find_list_layout(&root_children[3])?.expect("tags column must use ListLayout");
    let tags_list = tags_list_node.as_::<List>();
    assert_eq!(tags_list.row_count(), rows as u64);
    assert_eq!(
        tags_list.elements()?.row_count(),
        u64::try_from(total_list_elems).expect("positive element count"),
        "tags List elements row count must match terminal offset"
    );
    let tags_offset_segments = leaf_segment_row_counts(&tags_list.offsets()?)?;
    assert_eq!(
        tags_offset_segments,
        vec![16_384, 617],
        "tags List offsets segments must align to full + partial parent segments with +1 terminal offset"
    );
    let tags_offset_leaves = collect_persisted_flat_leaves(&file, &tags_list.offsets()?).await?;
    let mut exec = reader.create_execution_ctx();
    let mut actual_list_offsets: Vec<i32> = Vec::with_capacity(rows + 1);
    for (leaf, _, _) in tags_offset_leaves {
        let prim = leaf.execute::<PrimitiveArray>(&mut exec)?;
        for i in 0..prim.len() {
            let v: usize = prim
                .execute_scalar(i, &mut exec)?
                .as_primitive()
                .as_::<usize>()
                .expect("list offset fits usize");
            actual_list_offsets.push(i32::try_from(v).expect("offset fits i32"));
        }
    }
    assert_eq!(actual_list_offsets.len(), rows + 1);
    assert_eq!(actual_list_offsets, expected_list_offsets);
    assert_eq!(
        actual_list_offsets.last().copied(),
        Some(total_list_elems),
        "terminal List offset must equal child element count"
    );

    // Verify Map layout segment geometry across full + partial segments.
    let attrs_layout = &root_children[4];
    assert_eq!(attrs_layout.row_count(), rows as u64);
    assert_eq!(
        leaf_segment_row_counts(attrs_layout)?,
        vec![16_384, 616],
        "attrs Map segments must cover full + partial parent segments"
    );

    // Compare ALL columns (primitive, dict, Struct, List, Map, WyrdVariant)
    // across V1 and V2 scans against the exact source Arrow/Vortex input.
    let expected_storage = crate::vortex::storage_schema(&schema);
    let expected_vortex = reader
        .arrow()
        .from_arrow_record_batch(batch.clone(), &expected_storage)?;

    let v1_out = file.scan()?.into_array_stream()?.read_all().await?;
    assert_eq!(v1_out.len(), rows);

    for field in ["counter_id", "url", "nested", "tags", "attrs", "v"] {
        let expected_col = expected_vortex.clone().apply(&get_item(field, root()))?;
        let v1_col = v1_out.clone().apply(&get_item(field, root()))?;
        assert_arrays_eq(&v1_col, &expected_col, &mut exec);
    }

    // Also verify V2 scan parity across all V2-pipeline-supported columns
    // (primitive, front-coded Dict, Struct, Map, WyrdVariant; `vortex.list`
    // uses V1 only).
    {
        use futures_util::TryStreamExt;
        use vortex::array::arrays::ChunkedArray;
        use vortex::io::session::RuntimeSessionExt;
        use vortex::layout::scan::v2::ScanBuilder as V2ScanBuilder;
        use vortex::scan::execution::driver::ScanDriver;

        let v2_proj = vortex::expr::select(["counter_id", "url", "nested", "attrs", "v"], root())
            .bind(file.dtype())?;
        let v2_dtype = v2_proj.dtype().clone();
        let builder = V2ScanBuilder::new(reader.clone(), file.scan_file()).with_projection(v2_proj);
        let v2_batches: Vec<ArrayRef> = ScanDriver::new(reader.handle(), 1, true)
            .run(builder)
            .try_collect()
            .await?;
        let v2_out = ChunkedArray::try_new(v2_batches, v2_dtype)?.into_array();
        assert_eq!(v2_out.len(), rows);
        for field in ["counter_id", "url", "nested", "attrs", "v"] {
            let expected_col = expected_vortex.clone().apply(&get_item(field, root()))?;
            let v2_col = v2_out.clone().apply(&get_item(field, root()))?;
            assert_arrays_eq(&v2_col, &expected_col, &mut exec);
        }
    }

    // Also verify decoded Map entries/offsets/sizes directly against source.
    let v1_map = v1_out
        .clone()
        .apply(&get_item("attrs", root()))?
        .execute::<vortex::array::arrays::MapArray>(&mut exec)?;
    let map_entries = v1_map
        .entries()
        .clone()
        .execute::<vortex::array::arrays::ListViewArray>(&mut exec)?;
    let map_offsets = map_entries
        .offsets()
        .clone()
        .execute::<PrimitiveArray>(&mut exec)?;
    let map_sizes = map_entries
        .sizes()
        .clone()
        .execute::<PrimitiveArray>(&mut exec)?;
    let mut reconstructed_offsets: Vec<i32> = Vec::with_capacity(rows + 1);
    reconstructed_offsets.push(0);
    let mut running: i32 = 0;
    for i in 0..rows {
        let off: usize = map_offsets
            .execute_scalar(i, &mut exec)?
            .as_primitive()
            .as_::<usize>()
            .expect("map offset");
        let sz: usize = map_sizes
            .execute_scalar(i, &mut exec)?
            .as_primitive()
            .as_::<usize>()
            .expect("map size");
        assert_eq!(off, usize::try_from(running).expect("running >= 0"));
        running += i32::try_from(sz).expect("size fits i32");
        reconstructed_offsets.push(running);
    }
    assert_eq!(reconstructed_offsets, expected_map_offsets);
    assert_eq!(
        map_entries.elements().len(),
        usize::try_from(total_map_entries).expect("total map entries")
    );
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

/// Differential parity test case pairing a label, optional filter, and source predicate.
struct ParityCase {
    /// Case label for failure messages.
    name: &'static str,
    /// Optional predicate pushed down to V1/V2 scans.
    filter: Option<vortex::expr::Expression>,
    /// Equivalent row predicate evaluated against source URL strings.
    row_pred: fn(&str) -> bool,
}

/// Differential parity between V1 (`file.scan()`) and V2 (`ScanBuilder` +
/// `ScanDriver`) on a `WYRD_2026_12_0` front-coded `two_layer_compact` file
/// for full projections and pushed-down predicates (`=`, `LIKE`, and `>=`
/// comparison), plus exact `SumI128` file and zoned statistics when the sum
/// exceeds `i64::MAX`.
///
/// # Errors
///
/// Returns an error if batch construction, Arrow/Vortex conversion, file open,
/// or scan execution fails.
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
            Arc::new(TimestampMicrosecondArray::from(timestamps.clone()).with_timezone("UTC")),
            Arc::new(Int64Array::from(big_ids.clone())),
            Arc::new(StringArray::from(urls.clone())),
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

    // V1 vs V2 vs expected-source differential parity on full projection and
    // pushed-down predicates.
    let cases = [
        ParityCase {
            name: "full_projection",
            filter: None,
            row_pred: |_| true,
        },
        ParityCase {
            name: "eq_predicate",
            filter: Some(eq(
                get_item("url", root()),
                lit("https://wyrd.example.com/path/segment/07/item"),
            )),
            row_pred: |u| u == "https://wyrd.example.com/path/segment/07/item",
        },
        ParityCase {
            name: "like_predicate",
            filter: Some(like(get_item("url", root()), lit("%/segment/0_/item"))),
            row_pred: |u| {
                u.strip_prefix("https://wyrd.example.com/path/segment/0")
                    .and_then(|rest| rest.strip_suffix("/item"))
                    .is_some_and(|ch| ch.len() == 1)
            },
        },
        ParityCase {
            name: "order_comparison_predicate",
            filter: Some(gt_eq(
                get_item("url", root()),
                lit("https://wyrd.example.com/path/segment/10/item"),
            )),
            row_pred: |u| u >= "https://wyrd.example.com/path/segment/10/item",
        },
    ];

    let mut exec = reader.create_execution_ctx();
    for ParityCase {
        name,
        filter,
        row_pred,
    } in cases
    {
        let mut v1_scan = file.scan()?;
        if let Some(ref expr) = filter {
            v1_scan = v1_scan.with_filter(expr.clone().bind(file.dtype())?);
        }
        let v1_out = v1_scan.into_array_stream()?.read_all().await?;
        let v2_out = scan_v2_file(&reader, &file, filter).await?;

        let matching_indices: Vec<usize> = urls
            .iter()
            .enumerate()
            .filter_map(|(idx, u)| row_pred(u).then_some(idx))
            .collect();
        let expected_ts: Vec<i64> = matching_indices.iter().map(|&i| timestamps[i]).collect();
        let expected_big_ids: Vec<i64> = matching_indices.iter().map(|&i| big_ids[i]).collect();
        let expected_urls: Vec<String> =
            matching_indices.iter().map(|&i| urls[i].clone()).collect();
        let expected_batch = RecordBatch::try_new(
            Arc::clone(&schema),
            vec![
                Arc::new(TimestampMicrosecondArray::from(expected_ts).with_timezone("UTC")),
                Arc::new(Int64Array::from(expected_big_ids)),
                Arc::new(StringArray::from(expected_urls)),
            ],
        )?;
        let expected_vortex = reader
            .arrow()
            .from_arrow_record_batch(expected_batch, &schema)?;

        assert_eq!(
            v1_out.len(),
            matching_indices.len(),
            "{name}: V1 row count mismatch against source"
        );
        assert_eq!(
            v2_out.len(),
            matching_indices.len(),
            "{name}: V2 row count mismatch against source"
        );
        assert!(!v1_out.is_empty(), "{name}: expected non-empty result");
        for field in ["wyrd_ingested_at", "big_id", "url"] {
            let expected_col = expected_vortex.clone().apply(&get_item(field, root()))?;
            let v1_col = v1_out.clone().apply(&get_item(field, root()))?;
            let v2_col = v2_out.clone().apply(&get_item(field, root()))?;
            assert_arrays_eq(&v1_col, &expected_col, &mut exec);
            assert_arrays_eq(&v2_col, &expected_col, &mut exec);
        }
    }
    Ok(())
}

/// S2 contract test:
/// 1. Shared numeric compressor acceptance enforces >= 10% reduction across
///    non-Pco numeric candidates when opted in for the two-layer writer,
///    while un-gated compressors retain `after < before`.
/// 2. Small-NDV and uniform-segment sorted front-coded dictionaries keep
///    logical `U32` codes compressed with physical FastLanes bitpacking
///    (`Constant` is rejected).
/// 3. Exact final `NDV / rows <= 0.65` admits a slice even after a unique
///    leading prefix, while `> 0.65` falls back to exact flat strings.
///
/// # Errors
///
/// Returns an error if session initialization, compression, file open, layout
/// inspection, or scan execution fails.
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
    //    with the 10% gate enabled for the current two-layer writer, it must
    //    reject bitpacking and leave it uncompressed, while an un-gated
    //    compressor accepts it; whereas 20-bit values save ~37.5% >= 10% and
    //    must be compressed).
    let session = VortexSession::default();
    initialize(&session)?;
    let gated_compressor = BtrBlocksCompressorBuilder::from_session(&session)
        .exclude_pco()
        .exclude_zstd()
        .with_numeric_min_shrink_pct(Some(10))
        .build();
    let default_compressor = BtrBlocksCompressorBuilder::from_session(&session)
        .exclude_pco()
        .exclude_zstd()
        .build();
    let mut exec_ctx = session.create_execution_ctx();
    let near_full_width: Vec<u32> = (0..8_192_u32)
        .map(|i| (i.wrapping_mul(2_654_435_761)) & ((1_u32 << 30) - 1))
        .collect();
    let arr_30bit = vortex::array::arrays::PrimitiveArray::from_iter(near_full_width).into_array();
    let before_30 = arr_30bit.nbytes();
    let out_30 = gated_compressor.compress(&arr_30bit, &mut exec_ctx)?;
    assert_eq!(
        out_30.nbytes(),
        before_30,
        "gated non-Pco numeric candidate saving <10% (30-bit U32) must not be accepted (before={before_30}, after={})",
        out_30.nbytes()
    );
    let out_30_default = default_compressor.compress(&arr_30bit, &mut exec_ctx)?;
    assert!(
        out_30_default.nbytes() < before_30,
        "default un-gated compressor must still accept <10% non-Pco numeric candidate (before={before_30}, after={})",
        out_30_default.nbytes()
    );

    let narrow_20bit: Vec<u32> = (0..8_192_u32)
        .map(|i| (i.wrapping_mul(2_654_435_761)) & ((1_u32 << 20) - 1))
        .collect();
    let arr_20bit = vortex::array::arrays::PrimitiveArray::from_iter(narrow_20bit).into_array();
    let before_20 = arr_20bit.nbytes();
    let out_20 = gated_compressor.compress(&arr_20bit, &mut exec_ctx)?;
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
            Arc::new(StringArray::from(small_dict.clone())),
            Arc::new(StringArray::from(exact_65_dict.clone())),
            Arc::new(StringArray::from(high_ndv_flat.clone())),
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

    // Inspect actual persisted code leaves for small_dict and exact_65_dict:
    // both MUST be logical U32 AND physically FastLanes bitpacked (never Constant).
    for (col_name, col_layout) in [
        ("small_dict", &root_children[1]),
        ("exact_65_dict", &root_children[2]),
    ] {
        let dict_layout = find_dict_layout(col_layout)?
            .unwrap_or_else(|| panic!("{col_name} must use DictLayout"));
        let codes_layout = &dict_layout.children()?[1];
        let code_leaves = collect_persisted_flat_leaves(&file, codes_layout).await?;
        assert!(
            !code_leaves.is_empty(),
            "{col_name} must have persisted code leaves"
        );
        for (leaf, _, _) in code_leaves {
            assert!(
                matches!(leaf.dtype(), DType::Primitive(PType::U32, _)),
                "{col_name} persisted code leaf must be logical U32, got {:?}",
                leaf.dtype()
            );
            assert!(
                matches!(
                    leaf.encoding_id().as_ref(),
                    "fastlanes.bitpacked" | "fastlanes.bitpacked.v2"
                ),
                "{col_name} persisted code leaf must be physical FastLanes bitpacked (not Constant), got {}",
                leaf.encoding_id()
            );
        }
    }

    // Full V1/V2 readback parity against exact source strings.
    let v1_out = file.scan()?.into_array_stream()?.read_all().await?;
    let v2_out = scan_v2_file(&session, &file, None).await?;
    let expected_small =
        vortex::array::arrays::VarBinViewArray::from_iter_str(small_dict).into_array();
    let expected_exact65 =
        vortex::array::arrays::VarBinViewArray::from_iter_str(exact_65_dict).into_array();
    let expected_high_ndv =
        vortex::array::arrays::VarBinViewArray::from_iter_str(high_ndv_flat).into_array();
    for (field, expected) in [
        ("small_dict", expected_small),
        ("exact_65_dict", expected_exact65),
        ("high_ndv_flat", expected_high_ndv),
    ] {
        let v1_col = v1_out.clone().apply(&get_item(field, root()))?;
        let v2_col = v2_out.clone().apply(&get_item(field, root()))?;
        assert_arrays_eq(&v1_col, &expected, &mut exec_ctx);
        assert_arrays_eq(&v2_col, &expected, &mut exec_ctx);
    }

    // 3. Real file with an admitted 2-value dictionary whose 65,536-row segments
    //    each contain a single uniform code: persisted code leaves MUST still
    //    be physical FastLanes U32 (Constant must fail).
    let seg_rows = 65_536_usize;
    let total_uniform_rows = seg_rows * 2;
    let uniform_schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("uniform_seg_dict", DataType::Utf8, false),
    ]));
    let uniform_ts: Vec<i64> = (0..i64::try_from(total_uniform_rows).expect("fits i64"))
        .map(|i| 1_700_000_000_000_000 + i)
        .collect();
    let uniform_vals: Vec<String> = (0..total_uniform_rows)
        .map(|i| {
            if i < seg_rows {
                "seg-alpha".to_owned()
            } else {
                "seg-beta".to_owned()
            }
        })
        .collect();
    let uniform_batch = RecordBatch::try_new(
        Arc::clone(&uniform_schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(uniform_ts).with_timezone("UTC")),
            Arc::new(StringArray::from(uniform_vals.clone())),
        ],
    )
    .expect("build uniform batch");
    let mut uniform_writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        uniform_schema.as_ref(),
        "test-s2-uniform-code-leaf",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open uniform writer");
    uniform_writer
        .write(&uniform_batch)
        .expect("write uniform batch");
    let (_, _, uniform_bytes) = uniform_writer
        .finish(DataTenantId::new_v7(), None)
        .expect("finish uniform file");

    let uniform_file = session
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(uniform_bytes))?;
    let uniform_children = uniform_file.footer().layout().children()?;
    let uniform_dict_layout = find_dict_layout(&uniform_children[1])?
        .expect("uniform_seg_dict (2 distinct values) must use DictLayout");
    let uniform_codes_leaves =
        collect_persisted_flat_leaves(&uniform_file, &uniform_dict_layout.children()?[1]).await?;
    assert_eq!(
        uniform_codes_leaves.len(),
        2,
        "expected 2 segment code leaves for 2 x 65,536-row segments"
    );
    for (idx, (leaf, _, _)) in uniform_codes_leaves.iter().enumerate() {
        assert!(
            matches!(leaf.dtype(), DType::Primitive(PType::U32, _)),
            "uniform segment {idx} code leaf must be logical U32, got {:?}",
            leaf.dtype()
        );
        assert!(
            matches!(
                leaf.encoding_id().as_ref(),
                "fastlanes.bitpacked" | "fastlanes.bitpacked.v2"
            ),
            "uniform segment {idx} code leaf must be physical FastLanes bitpacked (Constant must fail), got {}",
            leaf.encoding_id()
        );
    }

    let expected_uniform =
        vortex::array::arrays::VarBinViewArray::from_iter_str(uniform_vals).into_array();
    let v1_uniform = uniform_file.scan()?.into_array_stream()?.read_all().await?;
    let v2_uniform = scan_v2_file(&session, &uniform_file, None).await?;
    assert_arrays_eq(
        &v1_uniform.apply(&get_item("uniform_seg_dict", root()))?,
        &expected_uniform,
        &mut exec_ctx,
    );
    assert_arrays_eq(
        &v2_uniform.apply(&get_item("uniform_seg_dict", root()))?,
        &expected_uniform,
        &mut exec_ctx,
    );
    Ok(())
}

/// R3 regression test for FIND-R12-06: the 10% numeric compression gate applies
/// only to the current `WYRD_2026_12_0` `two_layer_compact` strategy, while
/// Scribe retains its predecessor acceptance policy (`after < before` for
/// non-Pco numeric candidates), and the outer Zstd-3 wrapper keeps its
/// independent 20% shrink gate on serialized Layer-1 bytes.
///
/// # Errors
///
/// Returns an error if batch construction, file open, layout inspection, or
/// scan execution fails.
#[tokio::test]
async fn r3_numeric_gate_is_current_edition_only() -> VortexResult<()> {
    use arrow::array::{RecordBatch, TimestampMicrosecondArray, UInt8Array, UInt32Array};
    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
    use wyrd_spec::DataTenantId;

    use crate::vortex::{BifrostVortexWriter, VortexWriterOptions};

    // Deterministic `UInt8` fixture of 30,720 rows (30 x 1,024 FastLanes blocks,
    // before_nbytes = 30,720; 90% threshold = 27,648). `UInt8` skips Pco, so
    // `BitPacking(bw=7)` + `compress_patches` produces:
    //   packed = 26,880 B, chunk_offsets (30 x u8) = 30 B, each patch = 3 B (u16 + u8).
    // - 246 patches -> 26,880 + 30 + 246*3 = 27,648 B (exact 10.000% shrink -> accept)
    // - 247 patches -> 26,880 + 30 + 247*3 = 27,651 B (9.990% shrink -> reject in two_layer_compact, accept in Scribe)
    let n = 30_720_usize;
    let build_patched_u8 = |num_patches: usize| -> Vec<u8> {
        let mut out: Vec<u8> = (0..n)
            .map(|i| u8::try_from((i.wrapping_mul(37).wrapping_add(13)) & 0x7F).expect("fits u8"))
            .collect();
        for p in 0..num_patches {
            let idx = if p + 1 == num_patches {
                n - 1
            } else {
                (p * (n - 1)) / num_patches
            };
            // Alternate 128 and 255 so patch values are non-constant (1 B each).
            out[idx] = if p % 2 == 0 { 128 } else { 255 };
        }
        out
    };
    let below_10_vals = build_patched_u8(247);
    let exact_10_vals = build_patched_u8(246);

    // Independent outer wrapper 20% check:
    // - `wrap_reject_u32`: random 20-bit U32s pack cleanly in Layer-1 (~37.5%
    //   shrink), while Zstd-3 over random packed bits shrinks <20% -> unwrapped.
    // - `wrap_accept_u32`: repeated low-entropy 20-bit pattern packs in Layer-1
    //   and Zstd-3 over serialized Layer-1 shrinks >=20% -> outer wrapped.
    let wrap_reject_vals: Vec<u32> = (0..n)
        .map(|i| {
            let x = u32::try_from(i).expect("fits u32");
            x.wrapping_mul(2_654_435_761) ^ (x.wrapping_mul(2_246_822_519) >> 12)
        } & ((1_u32 << 20) - 1))
        .collect();
    let wrap_accept_vals: Vec<u32> = (0..n)
        .map(|i| {
            let v = u32::try_from(i % 256).expect("fits u32");
            (v << 12) | 0xA5A
        })
        .collect();

    let ts: Vec<i64> = (0..i64::try_from(n).expect("fits i64"))
        .map(|i| 1_700_000_000_000_000 + i)
        .collect();

    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("below_10_u8", DataType::UInt8, false),
        Field::new("exact_10_u8", DataType::UInt8, false),
        Field::new("wrap_reject_u32", DataType::UInt32, false),
        Field::new("wrap_accept_u32", DataType::UInt32, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts.clone()).with_timezone("UTC")),
            Arc::new(UInt8Array::from(below_10_vals.clone())),
            Arc::new(UInt8Array::from(exact_10_vals.clone())),
            Arc::new(UInt32Array::from(wrap_reject_vals.clone())),
            Arc::new(UInt32Array::from(wrap_accept_vals.clone())),
        ],
    )?;

    // 1. Current two-layer writer (`WYRD_2026_12_0` / `two_layer_compact: true`).
    let mut two_layer_writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        schema.as_ref(),
        "test-r3-two-layer-gate",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open two-layer writer");
    two_layer_writer
        .write(&batch)
        .expect("write two-layer batch");
    let (_, _, two_layer_bytes) = two_layer_writer
        .finish(DataTenantId::new_v7(), None)
        .expect("finish two-layer file");

    let session = VortexSession::default();
    initialize(&session)?;
    let two_layer_file = session
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(two_layer_bytes))?;
    let tl_children = two_layer_file.footer().layout().children()?;

    let tl_below = collect_persisted_flat_leaves(&two_layer_file, &tl_children[1]).await?;
    assert_eq!(tl_below.len(), 1);
    assert_eq!(
        tl_below[0].0.encoding_id().as_ref(),
        "vortex.primitive",
        "two_layer_compact must reject below-10% numeric compression (got {}, nbytes={})",
        tl_below[0].0.encoding_id(),
        tl_below[0].0.nbytes()
    );
    assert_eq!(tl_below[0].0.nbytes(), 30_720);

    let tl_exact = collect_persisted_flat_leaves(&two_layer_file, &tl_children[2]).await?;
    assert_eq!(tl_exact.len(), 1);
    assert!(
        matches!(
            tl_exact[0].0.encoding_id().as_ref(),
            "fastlanes.bitpacked" | "fastlanes.bitpacked.v2"
        ),
        "two_layer_compact must accept exact 10% numeric compression (got {}, nbytes={})",
        tl_exact[0].0.encoding_id(),
        tl_exact[0].0.nbytes()
    );
    assert_eq!(tl_exact[0].0.nbytes(), 27_648);

    // Check independent outer Zstd-3 wrapper 20% gate on serialized Layer-1 bytes.
    let tl_wrap_reject = collect_persisted_flat_leaves(&two_layer_file, &tl_children[3]).await?;
    assert_eq!(tl_wrap_reject.len(), 1);
    assert!(
        tl_wrap_reject[0].2.is_none(),
        "outer Zstd-3 wrapper must stay None when serialized Layer-1 shrinks <20% (disk={}, zstd={:?})",
        tl_wrap_reject[0].1,
        tl_wrap_reject[0].2
    );
    let tl_wrap_accept = collect_persisted_flat_leaves(&two_layer_file, &tl_children[4]).await?;
    assert_eq!(tl_wrap_accept.len(), 1);
    let raw_layer1_len = tl_wrap_accept[0]
        .2
        .expect("outer Zstd-3 wrapper must wrap when serialized Layer-1 shrinks >=20%");
    assert!(
        u64::try_from(tl_wrap_accept[0].1).expect("fits u64") * 100 <= raw_layer1_len * 80,
        "outer wrapper disk bytes ({}) must be <= 80% of serialized Layer-1 bytes ({raw_layer1_len})",
        tl_wrap_accept[0].1
    );

    // 2. Scribe control (`two_layer_compact: false`): must retain predecessor
    //    acceptance (`after < before`), accepting the below-10% candidate.
    let scribe_schema = Arc::new(Schema::new(vec![
        Field::new(
            "wyrd_ingested_at",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("below_10_u8", DataType::UInt8, false),
    ]));
    let scribe_batch = RecordBatch::try_new(
        Arc::clone(&scribe_schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(UInt8Array::from(below_10_vals.clone())),
        ],
    )?;
    let mut scribe_writer = BifrostVortexWriter::try_new_with_options(
        Vec::new(),
        scribe_schema.as_ref(),
        "test-r3-scribe-control",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: false,
            ..VortexWriterOptions::default()
        },
    )
    .expect("open scribe writer");
    scribe_writer
        .write(&scribe_batch)
        .expect("write scribe batch");
    let (_, _, scribe_bytes) = scribe_writer
        .finish(DataTenantId::new_v7(), None)
        .expect("finish scribe file");

    let scribe_file = session
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(scribe_bytes))?;
    let scribe_children = scribe_file.footer().layout().children()?;
    let scribe_below = collect_persisted_flat_leaves(&scribe_file, &scribe_children[1]).await?;
    assert_eq!(scribe_below.len(), 1);
    assert!(
        matches!(
            scribe_below[0].0.encoding_id().as_ref(),
            "fastlanes.bitpacked" | "fastlanes.bitpacked.v2"
        ),
        "Scribe must retain predecessor policy and accept below-10% non-Pco numeric candidate (got {}, nbytes={})",
        scribe_below[0].0.encoding_id(),
        scribe_below[0].0.nbytes()
    );
    assert_eq!(scribe_below[0].0.nbytes(), 27_651);

    // Verify exact readback on both files.
    let mut exec = session.create_execution_ctx();
    let tl_read = two_layer_file
        .scan()?
        .into_array_stream()?
        .read_all()
        .await?;
    assert_arrays_eq(
        &tl_read.clone().apply(&get_item("below_10_u8", root()))?,
        &PrimitiveArray::from_iter(below_10_vals.clone()).into_array(),
        &mut exec,
    );
    assert_arrays_eq(
        &tl_read.apply(&get_item("exact_10_u8", root()))?,
        &PrimitiveArray::from_iter(exact_10_vals).into_array(),
        &mut exec,
    );
    let scribe_read = scribe_file.scan()?.into_array_stream()?.read_all().await?;
    assert_arrays_eq(
        &scribe_read.apply(&get_item("below_10_u8", root()))?,
        &PrimitiveArray::from_iter(below_10_vals).into_array(),
        &mut exec,
    );
    Ok(())
}

/// Recursively finds the first `Dict` layout node in a column layout tree.
///
/// # Errors
///
/// Returns an error if reading layout children from the file footer fails.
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
