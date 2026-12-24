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

/// The one Wyrd edition admits `wyrd.byte_codes.v1`, so the writer may store
/// sorted dictionary codes at whole-byte widths.
#[test]
fn byte_codes_are_admitted() -> VortexResult<()> {
    use crate::vortex::edition::WYRD_2026_12_0;
    use vortex::editions::ComponentKind;

    let session = VortexSession::default();
    initialize(&session)?;
    assert!(
        session
            .editions()
            .components_in(&WYRD_2026_12_0, ComponentKind::Array)
            .iter()
            .any(|member| member.component_id.as_ref() == "wyrd.byte_codes.v1")
    );
    Ok(())
}

fn inspect_phase2_layouts(
    layout: &LayoutRef,
    found_sorted_front_coded_dict_with_zoned_codes: &mut bool,
    ids: &mut Vec<String>,
) -> VortexResult<()> {
    use vortex::layout::layouts::dict::{Dict, IndexedDict};
    use vortex::layout::layouts::zoned::Zoned;

    ids.push(layout.encoding_id().to_string());
    let children = layout.children()?;
    let is_sorted_front_coded = layout
        .as_opt::<Dict>()
        .is_some_and(|d| d.is_sorted() && d.is_front_coded())
        || layout
            .as_opt::<IndexedDict>()
            .is_some_and(|d| d.is_sorted() && d.is_front_coded());
    if is_sorted_front_coded && children.iter().any(|child| child.is::<Zoned>()) {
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
        if layout.is::<Zoned>() || layout.is::<vortex::layout::layouts::dict::VerbatimWithLengths>()
        {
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

/// Builds the `wyrd_ingested_at` UTC microsecond timestamp field used as the
/// `time_column` of the two-layer fixtures.
fn ingested_at_field() -> arrow::datatypes::Field {
    use arrow::datatypes::{DataType, Field, TimeUnit};

    Field::new(
        "wyrd_ingested_at",
        DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
        false,
    )
}

/// Writes `batch` as one in-memory Bifrost Vortex file for `object_identity`
/// with `options`, then opens it with metadata on `session`.
///
/// # Errors
///
/// Returns an error if the written file cannot be opened.
///
/// # Panics
///
/// Panics if the writer cannot be opened, written, or finished.
fn write_and_open(
    session: &VortexSession,
    batch: &arrow::array::RecordBatch,
    object_identity: &str,
    options: crate::vortex::VortexWriterOptions<'_>,
) -> VortexResult<vortex::file::VortexFile> {
    let mut writer = crate::vortex::BifrostVortexWriter::try_new_with_options(
        Vec::<u8>::new(),
        &batch.schema(),
        object_identity,
        options,
    )
    .expect("open writer");
    writer.write(batch).expect("write batch");
    let (_, _, raw_bytes) = writer
        .finish(wyrd_spec::DataTenantId::new_v7(), None)
        .expect("finish file");
    session
        .open_options()
        .include_metadata()
        .open_buffer(ByteBuffer::from(raw_bytes))
}

/// Whether `leaf` is physically FastLanes bitpacked.
fn is_fastlanes_bitpacked(leaf: &ArrayRef) -> bool {
    matches!(
        leaf.encoding_id().as_ref(),
        "fastlanes.bitpacked" | "fastlanes.bitpacked.v2"
    )
}

/// Builds the phase-2 `tags` list column: null, empty, null-element, and
/// two-value rows, with its expected `N + 1` offsets and element count.
fn phase2_tags_column(rows: usize) -> (ArrowArrayRef, Vec<i32>, i32) {
    use arrow::array::ListBuilder;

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
    (
        Arc::new(list_builder.finish()),
        expected_list_offsets,
        total_list_elems,
    )
}

/// Builds the phase-2 `attrs` map column: null, empty, empty-key/null-value,
/// and two-entry rows, with its expected `N + 1` offsets and entry count.
///
/// # Errors
///
/// Returns an error if a map row cannot be appended.
fn phase2_attrs_column(rows: usize) -> VortexResult<(ArrowArrayRef, Vec<i32>, i32)> {
    use arrow::array::{MapBuilder, StringBuilder};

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
    Ok((
        Arc::new(map_builder.finish()),
        expected_map_offsets,
        total_map_entries,
    ))
}

/// Builds the phase-2 `nested` struct column (`a: Int32`, `b: Utf8`) with null
/// and empty children, returning its fields and array.
///
/// # Errors
///
/// Returns an error if the struct array cannot be built.
fn phase2_nested_column(
    rows: usize,
    urls: &[String],
) -> VortexResult<(arrow::datatypes::Fields, ArrowArrayRef)> {
    use arrow::array::{Int32Array, StructArray};
    use arrow::datatypes::{DataType, Field, Fields};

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
    Ok((struct_fields, struct_col))
}

/// Builds the phase-2 `v` Variant column from null, empty-object, and scored
/// JSON rows, returning its field and storage-cast array.
///
/// # Errors
///
/// Returns an error if JSON-to-Variant conversion or the storage cast fails.
fn phase2_variant_column(rows: usize) -> VortexResult<(arrow::datatypes::Field, ArrowArrayRef)> {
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
    let variant_struct = arrow::array::StructArray::from(variant_arr);
    let variant_cast = arrow::compute::cast(&variant_struct, variant_field.data_type())?;
    Ok((variant_field, variant_cast))
}

/// Decodes every persisted offset leaf of a `List` offsets layout into `i32`
/// offsets, in file order.
///
/// # Errors
///
/// Returns an error if leaf collection or offset execution fails.
///
/// # Panics
///
/// Panics if an offset does not fit `usize` or `i32`.
async fn persisted_list_offsets(
    file: &vortex::file::VortexFile,
    offsets_layout: &LayoutRef,
    capacity: usize,
    exec: &mut vortex::array::ExecutionCtx,
) -> VortexResult<Vec<i32>> {
    let leaves = collect_persisted_flat_leaves(file, offsets_layout).await?;
    let mut offsets: Vec<i32> = Vec::with_capacity(capacity);
    for (leaf, _, _) in leaves {
        let prim = leaf.execute::<PrimitiveArray>(exec)?;
        for i in 0..prim.len() {
            let v: usize = prim
                .execute_scalar(i, exec)?
                .as_primitive()
                .as_::<usize>()
                .expect("list offset fits usize");
            offsets.push(i32::try_from(v).expect("offset fits i32"));
        }
    }
    Ok(offsets)
}

/// Asserts a V2 planner scan of the V2-supported phase-2 columns (`vortex.list`
/// is V1-only) matches `expected` column by column.
///
/// # Errors
///
/// Returns an error if projection binding, the V2 scan, or column extraction
/// fails.
///
/// # Panics
///
/// Panics if the row count or any column differs from `expected`.
async fn assert_phase2_v2_parity(
    reader: &VortexSession,
    file: &vortex::file::VortexFile,
    expected: &ArrayRef,
    rows: usize,
    exec: &mut vortex::array::ExecutionCtx,
) -> VortexResult<()> {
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
        let expected_col = expected.clone().apply(&get_item(field, root()))?;
        let v2_col = v2_out.clone().apply(&get_item(field, root()))?;
        assert_arrays_eq(&v2_col, &expected_col, exec);
    }
    Ok(())
}

/// Asserts the decoded `attrs` map in `v1_out` rebuilds `expected_offsets`
/// from its entry offsets and sizes and holds `total_entries` elements.
///
/// # Errors
///
/// Returns an error if map, entry, offset, or size execution fails.
///
/// # Panics
///
/// Panics if the reconstructed offsets or entry count differ.
fn assert_phase2_map_offsets(
    v1_out: &ArrayRef,
    rows: usize,
    expected_offsets: &[i32],
    total_entries: i32,
    exec: &mut vortex::array::ExecutionCtx,
) -> VortexResult<()> {
    use vortex::array::arrays::listview::ListViewArraySlotsExt;
    use vortex::array::arrays::map::MapArraySlotsExt;

    let v1_map = v1_out
        .clone()
        .apply(&get_item("attrs", root()))?
        .execute::<vortex::array::arrays::MapArray>(exec)?;
    let map_entries = v1_map
        .entries()
        .clone()
        .execute::<vortex::array::arrays::ListViewArray>(exec)?;
    let map_offsets = map_entries
        .offsets()
        .clone()
        .execute::<PrimitiveArray>(exec)?;
    let map_sizes = map_entries
        .sizes()
        .clone()
        .execute::<PrimitiveArray>(exec)?;
    let mut reconstructed_offsets: Vec<i32> = Vec::with_capacity(rows + 1);
    reconstructed_offsets.push(0);
    let mut running: i32 = 0;
    for i in 0..rows {
        let off: usize = map_offsets
            .execute_scalar(i, exec)?
            .as_primitive()
            .as_::<usize>()
            .expect("map offset");
        let sz: usize = map_sizes
            .execute_scalar(i, exec)?
            .as_primitive()
            .as_::<usize>()
            .expect("map size");
        assert_eq!(off, usize::try_from(running).expect("running >= 0"));
        running += i32::try_from(sz).expect("size fits i32");
        reconstructed_offsets.push(running);
    }
    assert_eq!(reconstructed_offsets, expected_offsets);
    assert_eq!(
        map_entries.elements().len(),
        usize::try_from(total_entries).expect("total map entries")
    );
    Ok(())
}

/// Asserts the phase-2 `tags` column uses a `List` layout whose `N + 1`
/// offsets span the full and partial parent segments, decode to
/// `expected_list_offsets`, and end at `total_list_elems`.
///
/// # Errors
///
/// Returns an error if layout traversal or offset decoding fails.
///
/// # Panics
///
/// Panics if the column has no `List` layout or any geometry differs.
async fn assert_phase2_tags_list(
    file: &vortex::file::VortexFile,
    tags_layout: &LayoutRef,
    rows: usize,
    expected_list_offsets: &[i32],
    total_list_elems: i32,
    exec: &mut vortex::array::ExecutionCtx,
) -> VortexResult<()> {
    use vortex::layout::layouts::list::List;

    let tags_list_node = find_list_layout(tags_layout)?.expect("tags column must use ListLayout");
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
    let actual_list_offsets =
        persisted_list_offsets(file, &tags_list.offsets()?, rows + 1, exec).await?;
    assert_eq!(actual_list_offsets.len(), rows + 1);
    assert_eq!(actual_list_offsets, expected_list_offsets);
    assert_eq!(
        actual_list_offsets.last().copied(),
        Some(total_list_elems),
        "terminal List offset must equal child element count"
    );
    Ok(())
}

/// Asserts the phase-2 file holds a sorted, front-coded `Dict` with `Zoned`
/// codes plus Wyrd's `WyrdBloom`, `WyrdVariant`, and `vortex.list` layouts.
///
/// # Errors
///
/// Returns an error if reading layout children fails.
///
/// # Panics
///
/// Panics if any expected layout is missing.
fn assert_phase2_owned_layouts(file: &vortex::file::VortexFile) -> VortexResult<()> {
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
    Ok(())
}

/// `WYRD_2026_12_1` `two_layer_compact` file round-trips sorted
/// front-coded `u32` `IndexedDict` (with per-granule `Zoned` dict codes),
/// `SumV2` integer statistics, and full Bifrost complex types (`Struct`,
/// `List`, `Map`, `WyrdVariant`, `WyrdBloom`), including empty/null children
/// and full plus partial granules.
///
/// # Errors
///
/// Returns an error if batch construction, Arrow/Vortex conversion, file open,
/// layout inspection, or scan execution fails.
#[tokio::test]
async fn test_wyrd_2026_12_1_two_layer_compact_dict_sumv2_and_complex_types() -> VortexResult<()> {
    use arrow::array::{Int32Array, RecordBatch};
    use arrow::datatypes::{DataType, Field, Schema};
    use std::collections::HashMap;

    use crate::tables::fields::PARQUET_FIELD_ID;
    use crate::vortex::VortexWriterOptions;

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

    let (list_col, expected_list_offsets, total_list_elems) = phase2_tags_column(rows);
    let (map_col, expected_map_offsets, total_map_entries) = phase2_attrs_column(rows)?;
    let (struct_fields, struct_col) = phase2_nested_column(rows, &urls)?;
    let (variant_field, variant_cast) = phase2_variant_column(rows)?;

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
    let reader = VortexSession::default();
    initialize(&reader)?;
    let file = write_and_open(
        &reader,
        &batch,
        "test-phase2-object",
        VortexWriterOptions {
            bloom_columns: &bloom_cols,
            row_block_size: Some(16_384),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )?;

    assert_phase2_owned_layouts(&file)?;

    // Verify List layout geometry: N+1 offsets across full + partial segments,
    // terminal offset matching element count, and child element range.
    let root_children = file.footer().layout().children()?;
    let mut exec = reader.create_execution_ctx();
    assert_phase2_tags_list(
        &file,
        &root_children[3],
        rows,
        &expected_list_offsets,
        total_list_elems,
        &mut exec,
    )
    .await?;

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
    assert_phase2_v2_parity(&reader, &file, &expected_vortex, rows, &mut exec).await?;

    // Also verify decoded Map entries/offsets/sizes directly against source.
    assert_phase2_map_offsets(
        &v1_out,
        rows,
        &expected_map_offsets,
        total_map_entries,
        &mut exec,
    )?;
    Ok(())
}

/// Collects leaf segment row counts for a column layout, unwrapping `Zoned`,
/// `Dict` (via codes child), and `List` (via parent-row offsets child).
fn leaf_segment_row_counts(layout: &LayoutRef) -> VortexResult<Vec<u64>> {
    use vortex::layout::layouts::chunked::Chunked;
    use vortex::layout::layouts::dict::{Dict, IndexedDict, VerbatimWithLengths};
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
    if layout.is::<Zoned>() || layout.is::<VerbatimWithLengths>() {
        let children = layout.children()?;
        return leaf_segment_row_counts(&children[0]);
    }
    if layout.is::<Dict>() || layout.is::<IndexedDict>() {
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

/// Asserts every column of the uniform-alignment fixture (time, numeric,
/// dictionary, nested struct children, and `List` offsets with their `N + 1`
/// terminal offset) shares `expected_boundaries` segment row counts.
///
/// # Errors
///
/// Returns an error if reading layout children fails.
///
/// # Panics
///
/// Panics if the column count or any segment boundary differs.
fn assert_uniform_segment_boundaries(
    file: &vortex::file::VortexFile,
    expected_boundaries: &[u64],
) -> VortexResult<()> {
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
    let mut expected_list_offsets = expected_boundaries.to_vec();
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
    use arrow::datatypes::{DataType, Field, Fields, Schema};

    use crate::vortex::VortexWriterOptions;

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
        ingested_at_field(),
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

    let reader = VortexSession::default();
    initialize(&reader)?;
    let file = write_and_open(
        &reader,
        &batch,
        "test-uniform-segment-alignment",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            row_block_size: Some(segment_rows),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )?;

    assert_uniform_segment_boundaries(&file, &expected_boundaries)?;
    Ok(())
}

/// A two-layer compact file written with Forge's small-target `1_024`-row
/// block still closes every full segment over two `1_024`-row granules, so a
/// point read that keeps one segment can skip the other granule by its zone
/// map instead of reading the whole segment.
///
/// # Errors
///
/// Returns an error when the batch cannot be built or the file's layout
/// children cannot be read.
///
/// # Panics
///
/// Panics when the key column's segments are not two granules long or its
/// granule is not `1_024` rows.
#[tokio::test]
async fn test_two_layer_compact_small_row_block_spans_two_granules_per_segment() -> VortexResult<()>
{
    use arrow::array::{Int64Array, RecordBatch, TimestampMicrosecondArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use vortex::layout::layouts::zoned::Zoned;

    use crate::vortex::VortexWriterOptions;

    let total_rows = 5_000_i64;
    let schema = Arc::new(Schema::new(vec![
        ingested_at_field(),
        Field::new("key_id", DataType::Int64, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(
                TimestampMicrosecondArray::from_iter_values(
                    (0..total_rows).map(|i| 1_700_000_000_000_000 + i * 1_000),
                )
                .with_timezone("UTC"),
            ),
            Arc::new(Int64Array::from_iter_values(0..total_rows)),
        ],
    )?;

    let reader = VortexSession::default();
    initialize(&reader)?;
    let file = write_and_open(
        &reader,
        &batch,
        "test-small-row-block-granules",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            row_block_size: Some(1_024),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )?;

    let key = &file.footer().layout().children()?[1];
    assert_eq!(
        leaf_segment_row_counts(key)?,
        vec![2_048, 2_048, 904],
        "key_id segments span two granules each"
    );
    let zoned_node = find_zoned_layout(key)?.expect("key_id column should have ZonedLayout");
    let zoned = zoned_node.as_::<Zoned>();
    assert_eq!(zoned.zone_len(), 1_024, "key_id granule rows");
    Ok(())
}

/// Recursively unwraps transparent single-child wrappers (`WyrdNdv`,
/// `WyrdBloom`, `WyrdAutoBloom`) to find a column's `Zoned` layout.
fn find_zoned_layout(layout: &LayoutRef) -> VortexResult<Option<LayoutRef>> {
    use vortex::layout::layouts::zoned::Zoned;

    if layout.is::<Zoned>() {
        return Ok(Some(layout.clone()));
    }
    let children = layout.children()?;
    if children.len() == 1 && children[0].row_count() == layout.row_count() {
        return find_zoned_layout(&children[0]);
    }
    Ok(None)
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

/// Asserts the `big_id` column persists `vortex.sum_i128` in its zoned
/// statistics and an exact file-level `SumI128` equal to `expected_sum_i128`.
///
/// # Errors
///
/// Returns an error if reading layout children fails.
///
/// # Panics
///
/// Panics if the zoned aggregate or the exact file statistic is missing or
/// differs.
fn assert_big_id_sum_i128(
    file: &vortex::file::VortexFile,
    expected_sum_i128: i128,
) -> VortexResult<()> {
    use vortex::array::aggregate_fn::fns::sum_i128::{SumI128, sum_i128_decimal_dtype};
    use vortex::array::aggregate_fn::{AggregateFnVTableExt, EmptyOptions};
    use vortex::array::dtype::Nullability;
    use vortex::array::scalar::{DecimalValue, Scalar};
    use vortex::array::stats::Precision;
    use vortex::layout::layouts::zoned::Zoned;

    let root_children = file.footer().layout().children()?;
    let big_id_zoned_node =
        find_zoned_layout(&root_children[1])?.expect("big_id column should have ZonedLayout");
    let big_id_zoned = big_id_zoned_node.as_::<Zoned>();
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
    Ok(())
}

/// Builds the V1/V2 differential parity cases over the `url` column: full
/// projection, `=`, `LIKE`, and `>=` predicates.
fn front_coded_parity_cases() -> [ParityCase; 4] {
    use vortex::expr::{gt_eq, like};

    [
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
    ]
}

/// Builds the source rows at `matching_indices` as the expected batch of a
/// parity case.
///
/// # Errors
///
/// Returns an error if the batch does not match `schema`.
fn parity_expected_batch(
    schema: &arrow::datatypes::SchemaRef,
    matching_indices: &[usize],
    timestamps: &[i64],
    big_ids: &[i64],
    urls: &[String],
) -> VortexResult<arrow::array::RecordBatch> {
    use arrow::array::{Int64Array, RecordBatch, TimestampMicrosecondArray};

    let expected_ts: Vec<i64> = matching_indices.iter().map(|&i| timestamps[i]).collect();
    let expected_big_ids: Vec<i64> = matching_indices.iter().map(|&i| big_ids[i]).collect();
    let expected_urls: Vec<String> = matching_indices.iter().map(|&i| urls[i].clone()).collect();
    Ok(RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(expected_ts).with_timezone("UTC")),
            Arc::new(Int64Array::from(expected_big_ids)),
            Arc::new(StringArray::from(expected_urls)),
        ],
    )?)
}

/// Differential parity between V1 (`file.scan()`) and V2 (`ScanBuilder` +
/// `ScanDriver`) on a `WYRD_2026_12_1` front-coded `two_layer_compact` file
/// for full projections and pushed-down predicates (`=`, `LIKE`, and `>=`
/// comparison), plus exact `SumI128` file and zoned statistics when the sum
/// exceeds `i64::MAX`.
///
/// # Errors
///
/// Returns an error if batch construction, Arrow/Vortex conversion, file open,
/// or scan execution fails.
#[tokio::test]
async fn test_wyrd_2026_12_1_v1_v2_front_coded_dict_parity_and_sum_i128() -> VortexResult<()> {
    use arrow::array::{Int64Array, RecordBatch, TimestampMicrosecondArray};
    use arrow::datatypes::{DataType, Field, Schema};

    use crate::vortex::VortexWriterOptions;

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
        ingested_at_field(),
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

    let reader = VortexSession::default();
    initialize(&reader)?;
    let file = write_and_open(
        &reader,
        &batch,
        "test-v1-v2-parity-sum-i128",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )?;

    let mut found_dict = false;
    let mut ids = Vec::new();
    inspect_phase2_layouts(file.footer().layout(), &mut found_dict, &mut ids)?;
    assert!(
        found_dict,
        "expected sorted, front-coded DictLayout; layouts={ids:?}"
    );

    // Verify `vortex.sum_i128` is persisted in both zoned stats and file stats
    // with exact 128-bit precision (> i64::MAX).
    assert_big_id_sum_i128(&file, expected_sum_i128)?;

    // V1 vs V2 vs expected-source differential parity on full projection and
    // pushed-down predicates.
    let cases = front_coded_parity_cases();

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
        let expected_batch =
            parity_expected_batch(&schema, &matching_indices, &timestamps, &big_ids, &urls)?;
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

/// Asserts the shared numeric compressor's 10% gate: a gated non-Pco
/// compressor rejects a 30-bit `U32` candidate (~6.25% saving) that an
/// un-gated compressor accepts, and accepts a 20-bit candidate (~37.5%).
///
/// # Errors
///
/// Returns an error if compression fails.
///
/// # Panics
///
/// Panics if either gate decision is wrong.
fn assert_numeric_10pct_gate(
    session: &VortexSession,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) -> VortexResult<()> {
    use vortex::array::IntoArray as _;
    use vortex::compressor::BtrBlocksCompressorBuilder;

    let gated_compressor = BtrBlocksCompressorBuilder::from_session(session)
        .exclude_pco()
        .exclude_zstd()
        .with_numeric_min_shrink_pct(Some(10))
        .build();
    let default_compressor = BtrBlocksCompressorBuilder::from_session(session)
        .exclude_pco()
        .exclude_zstd()
        .build();
    let near_full_width: Vec<u32> = (0..8_192_u32)
        .map(|i| (i.wrapping_mul(2_654_435_761)) & ((1_u32 << 30) - 1))
        .collect();
    let arr_30bit = vortex::array::arrays::PrimitiveArray::from_iter(near_full_width).into_array();
    let before_30 = arr_30bit.nbytes();
    let out_30 = gated_compressor.compress(&arr_30bit, exec_ctx)?;
    assert_eq!(
        out_30.nbytes(),
        before_30,
        "gated non-Pco numeric candidate saving <10% (30-bit U32) must not be accepted (before={before_30}, after={})",
        out_30.nbytes()
    );
    let out_30_default = default_compressor.compress(&arr_30bit, exec_ctx)?;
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
    let out_20 = gated_compressor.compress(&arr_20bit, exec_ctx)?;
    assert!(
        out_20.nbytes().saturating_mul(10) <= before_20.saturating_mul(9),
        "numeric candidate saving >=10% (20-bit U32) must be accepted (before={before_20}, after={})",
        out_20.nbytes()
    );
    Ok(())
}

/// The S2 dictionary-threshold fixture: its batch plus the source strings of
/// `small_dict`, `saving_dict`, and `unsaving_flat`.
type S2ThresholdFixture = (
    arrow::array::RecordBatch,
    Vec<String>,
    Vec<String>,
    Vec<String>,
);

/// Builds 10,000 rows with a small-NDV (4) dictionary column, two columns of
/// 19-byte values that repeat only after a unique leading prefix, and
/// `UInt32`/`Int64` numeric columns. A dictionary saves a tenth of such rows
/// with up to 6,475 distinct values, the last block of codes being constant:
/// `saving_dict` has 6,300 and `unsaving_flat` 6,550.
///
/// # Panics
///
/// Panics if a row count does not fit its integer type or the batch is invalid.
fn s2_threshold_batch() -> S2ThresholdFixture {
    use arrow::array::{Int64Array, RecordBatch, TimestampMicrosecondArray, UInt32Array};
    use arrow::datatypes::{DataType, Field, Schema};

    let n = 10_000_usize;
    let schema = Arc::new(Schema::new(vec![
        ingested_at_field(),
        Field::new("small_dict", DataType::Utf8, false),
        Field::new("saving_dict", DataType::Utf8, false),
        Field::new("unsaving_flat", DataType::Utf8, false),
        Field::new("num_col", DataType::UInt32, false),
        Field::new("int_col", DataType::Int64, false),
    ]));
    let n_i64 = i64::try_from(n).expect("n fits i64");
    let ts: Vec<i64> = (0..n_i64).map(|i| 1_700_000_000_000_000 + i).collect();
    let small_dict: Vec<String> = (0..n).map(|i| format!("tag-{}", i % 4)).collect();
    let saving_dict: Vec<String> = (0..n)
        .map(|i| {
            if i < 6_300 {
                format!("prefix-unique-{i:05}")
            } else {
                "prefix-unique-00000".to_owned()
            }
        })
        .collect();
    let unsaving_flat: Vec<String> = (0..n)
        .map(|i| {
            if i < 6_550 {
                format!("prefix-unique-{i:05}")
            } else {
                "prefix-unique-00000".to_owned()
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
            Arc::new(StringArray::from(saving_dict.clone())),
            Arc::new(StringArray::from(unsaving_flat.clone())),
            Arc::new(UInt32Array::from(nums)),
            Arc::new(Int64Array::from(ints)),
        ],
    )
    .expect("build batch");
    (batch, small_dict, saving_dict, unsaving_flat)
}

/// Asserts `col_layout` holds a sorted, front-coded `Dict` whose codes are
/// logical `U32`.
///
/// # Errors
///
/// Returns an error if reading layout children fails.
///
/// # Panics
///
/// Panics if the column has no `Dict` layout or any property differs.
fn assert_sorted_front_coded_u32_dict(col_name: &str, col_layout: &LayoutRef) -> VortexResult<()> {
    use vortex::dtype::{DType, PType};
    use vortex::layout::layouts::dict::{Dict, IndexedDict};

    let dict_layout =
        find_dict_layout(col_layout)?.unwrap_or_else(|| panic!("{col_name} must use DictLayout"));
    let (is_sorted, is_front_coded) = if let Some(d) = dict_layout.as_opt::<Dict>() {
        (d.is_sorted(), d.is_front_coded())
    } else if let Some(d) = dict_layout.as_opt::<IndexedDict>() {
        (d.is_sorted(), d.is_front_coded())
    } else {
        panic!("{col_name} must use Dict or IndexedDict layout");
    };
    assert!(is_sorted, "{col_name} must be sorted");
    assert!(is_front_coded, "{col_name} must be front-coded");
    let codes_dtype = dict_layout.children()?[1].dtype().clone();
    assert!(
        matches!(codes_dtype, DType::Primitive(PType::U32, _)),
        "{col_name} codes must stay logical U32 (never narrowed to U8/U16), got {codes_dtype:?}"
    );
    Ok(())
}

/// Asserts every persisted code leaf of `col_layout`'s `Dict` is logical `U32`
/// and physically `wyrd.byte_codes.v1` (never `Constant`), returning the leaf
/// count.
///
/// # Errors
///
/// Returns an error if layout traversal or leaf decoding fails.
///
/// # Panics
///
/// Panics if the column has no `Dict` layout or a leaf has the wrong dtype or
/// encoding.
async fn assert_byte_width_dict_codes(
    file: &vortex::file::VortexFile,
    col_name: &str,
    col_layout: &LayoutRef,
) -> VortexResult<usize> {
    use vortex::dtype::{DType, PType};

    let dict_layout =
        find_dict_layout(col_layout)?.unwrap_or_else(|| panic!("{col_name} must use DictLayout"));
    let code_leaves = collect_persisted_flat_leaves(file, &dict_layout.children()?[1]).await?;
    for (idx, (leaf, _, _)) in code_leaves.iter().enumerate() {
        assert!(
            matches!(leaf.dtype(), DType::Primitive(PType::U32, _)),
            "{col_name} persisted code leaf {idx} must be logical U32, got {:?}",
            leaf.dtype()
        );
        assert!(
            leaf.encoding_id().as_ref() == "wyrd.byte_codes.v1",
            "{col_name} persisted code leaf {idx} must store whole-byte codes, got {}",
            leaf.encoding_id()
        );
    }
    Ok(code_leaves.len())
}

/// Asserts V1 and V2 scans of `file` both decode each `(field, expected)`
/// column exactly.
///
/// # Errors
///
/// Returns an error if either scan or column extraction fails.
///
/// # Panics
///
/// Panics if any decoded column differs from its source.
async fn assert_v1_v2_columns(
    session: &VortexSession,
    file: &vortex::file::VortexFile,
    columns: Vec<(&str, ArrayRef)>,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) -> VortexResult<()> {
    let v1_out = file.scan()?.into_array_stream()?.read_all().await?;
    let v2_out = scan_v2_file(session, file, None).await?;
    for (field, expected) in columns {
        let v1_col = v1_out.clone().apply(&get_item(field, root()))?;
        let v2_col = v2_out.clone().apply(&get_item(field, root()))?;
        assert_arrays_eq(&v1_col, &expected, exec_ctx);
        assert_arrays_eq(&v2_col, &expected, exec_ctx);
    }
    Ok(())
}

/// Asserts an admitted 2-value dictionary whose two 65,536-row segments each
/// hold one uniform code still persists byte-width `U32` code leaves (never
/// `Constant`) and reads back exactly through V1 and V2.
///
/// # Errors
///
/// Returns an error if the batch, file open, layout inspection, or scans fail.
///
/// # Panics
///
/// Panics if the leaf count, a leaf encoding, or the readback differs.
async fn assert_uniform_segment_dict_codes(
    session: &VortexSession,
    exec_ctx: &mut vortex::array::ExecutionCtx,
) -> VortexResult<()> {
    use arrow::array::{RecordBatch, TimestampMicrosecondArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use vortex::array::IntoArray as _;

    use crate::vortex::VortexWriterOptions;

    let seg_rows = 65_536_usize;
    let total_uniform_rows = seg_rows * 2;
    let uniform_schema = Arc::new(Schema::new(vec![
        ingested_at_field(),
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
    let uniform_file = write_and_open(
        session,
        &uniform_batch,
        "test-s2-uniform-code-leaf",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )?;
    let uniform_children = uniform_file.footer().layout().children()?;
    let leaf_count =
        assert_byte_width_dict_codes(&uniform_file, "uniform_seg_dict", &uniform_children[1])
            .await?;
    assert_eq!(
        leaf_count, 2,
        "expected 2 segment code leaves for 2 x 65,536-row segments"
    );

    let expected_uniform =
        vortex::array::arrays::VarBinViewArray::from_iter_str(uniform_vals).into_array();
    assert_v1_v2_columns(
        session,
        &uniform_file,
        vec![("uniform_seg_dict", expected_uniform)],
        exec_ctx,
    )
    .await
}

/// S2 contract test:
/// 1. Shared numeric compressor acceptance enforces >= 10% reduction across
///    non-Pco numeric candidates when opted in for the two-layer writer,
///    while un-gated compressors retain `after < before`.
/// 2. Small-NDV and uniform-segment sorted front-coded dictionaries keep
///    logical `U32` codes stored as `wyrd.byte_codes.v1` (never `Constant`).
/// 3. A slice whose dictionary saves a tenth of the plain rows is admitted
///    even after a unique leading prefix, while one that saves less falls back
///    to exact flat strings.
///
/// # Errors
///
/// Returns an error if session initialization, compression, file open, layout
/// inspection, or scan execution fails.
#[tokio::test]
async fn test_wyrd_2026_12_1_s2_u32_byte_codes_dict_threshold_and_numeric_10pct_gate()
-> VortexResult<()> {
    use vortex::array::IntoArray as _;

    use crate::vortex::VortexWriterOptions;

    // 1. Numeric 10% gate on a non-Pco numeric candidate (U32 values needing
    //    30 bits/value -> FastLanes bitpacking saves only ~6.25% < 10%, so
    //    with the 10% gate enabled for the current two-layer writer, it must
    //    reject bitpacking and leave it uncompressed, while an un-gated
    //    compressor accepts it; whereas 20-bit values save ~37.5% >= 10% and
    //    must be compressed).
    let session = VortexSession::default();
    initialize(&session)?;
    let mut exec_ctx = session.create_execution_ctx();
    assert_numeric_10pct_gate(&session, &mut exec_ctx)?;

    // 2. Real file write: small NDV (4 distinct), then unique-prefix columns
    //    whose dictionaries save just over and just under a tenth of the rows.
    let (batch, small_dict, saving_dict, unsaving_flat) = s2_threshold_batch();
    let file = write_and_open(
        &session,
        &batch,
        "test-s2-contract",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )?;
    let root_children = file.footer().layout().children()?;

    // small_dict (col 1): MUST be sorted front-coded DictLayout with logical U32 codes!
    assert_sorted_front_coded_u32_dict("small_dict", &root_children[1])?;
    // saving_dict (col 2): saves over a tenth, so it MUST be admitted as DictLayout with U32 codes!
    assert_sorted_front_coded_u32_dict("saving_dict", &root_children[2])?;

    // unsaving_flat (col 3): saves under a tenth, so it MUST fall back to flat strings!
    assert!(
        find_dict_layout(&root_children[3])?.is_none(),
        "unsaving_flat saves under a tenth and must reject dictionary encoding"
    );

    // Inspect actual persisted code leaves for small_dict and saving_dict:
    // both MUST be logical U32 stored as byte codes (never Constant).
    for (col_name, col_layout) in [
        ("small_dict", &root_children[1]),
        ("saving_dict", &root_children[2]),
    ] {
        let leaf_count = assert_byte_width_dict_codes(&file, col_name, col_layout).await?;
        assert!(leaf_count > 0, "{col_name} must have persisted code leaves");
    }

    // Full V1/V2 readback parity against exact source strings.
    let expected_small =
        vortex::array::arrays::VarBinViewArray::from_iter_str(small_dict).into_array();
    let expected_saving =
        vortex::array::arrays::VarBinViewArray::from_iter_str(saving_dict).into_array();
    let expected_unsaving =
        vortex::array::arrays::VarBinViewArray::from_iter_str(unsaving_flat).into_array();
    assert_v1_v2_columns(
        &session,
        &file,
        vec![
            ("small_dict", expected_small),
            ("saving_dict", expected_saving),
            ("unsaving_flat", expected_unsaving),
        ],
        &mut exec_ctx,
    )
    .await?;

    // 3. Real file with an admitted 2-value dictionary whose 65,536-row segments
    //    each contain a single uniform code: persisted code leaves MUST still
    //    be byte codes (never Constant).
    assert_uniform_segment_dict_codes(&session, &mut exec_ctx).await
}

/// Builds `n` deterministic 7-bit `UInt8` values with `num_patches` evenly
/// spread out-of-range (`128` / `255`) patches, the last at row `n - 1`.
///
/// # Panics
///
/// Panics if a base value does not fit `u8`.
fn patched_u8(n: usize, num_patches: usize) -> Vec<u8> {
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
}

/// Asserts the R3 two-layer file rejects the below-10% `UInt8` candidate,
/// accepts the exact-10% candidate, and applies the independent outer Zstd-3
/// 20% gate to the `wrap_reject_u32` and `wrap_accept_u32` columns.
///
/// # Errors
///
/// Returns an error if layout traversal or leaf decoding fails.
///
/// # Panics
///
/// Panics if any leaf count, encoding, size, or wrapper decision differs.
async fn assert_r3_two_layer_leaves(two_layer_file: &vortex::file::VortexFile) -> VortexResult<()> {
    let tl_children = two_layer_file.footer().layout().children()?;

    let tl_below = collect_persisted_flat_leaves(two_layer_file, &tl_children[1]).await?;
    assert_eq!(tl_below.len(), 1);
    assert_eq!(
        tl_below[0].0.encoding_id().as_ref(),
        "vortex.primitive",
        "two_layer_compact must reject below-10% numeric compression (got {}, nbytes={})",
        tl_below[0].0.encoding_id(),
        tl_below[0].0.nbytes()
    );
    assert_eq!(tl_below[0].0.nbytes(), 30_720);

    let tl_exact = collect_persisted_flat_leaves(two_layer_file, &tl_children[2]).await?;
    assert_eq!(tl_exact.len(), 1);
    assert_eq!(
        tl_exact[0].0.encoding_id().as_ref(),
        "wyrd.byte_for.v1",
        "two_layer_compact must accept >=10% ByteFor numeric compression (got {}, nbytes={})",
        tl_exact[0].0.encoding_id(),
        tl_exact[0].0.nbytes()
    );
    assert!(
        tl_exact[0].0.nbytes() * 10 <= 122_880 * 9,
        "accepted ByteFor leaf must save at least 10% (nbytes={})",
        tl_exact[0].0.nbytes()
    );

    // Check independent outer Zstd-3 wrapper 20% gate on serialized Layer-1 bytes.
    let tl_wrap_reject = collect_persisted_flat_leaves(two_layer_file, &tl_children[3]).await?;
    assert_eq!(tl_wrap_reject.len(), 1);
    assert!(
        tl_wrap_reject[0].2.is_none(),
        "outer Zstd-3 wrapper must stay None when serialized Layer-1 shrinks <20% (disk={}, zstd={:?})",
        tl_wrap_reject[0].1,
        tl_wrap_reject[0].2
    );
    let tl_wrap_accept = collect_persisted_flat_leaves(two_layer_file, &tl_children[4]).await?;
    assert_eq!(tl_wrap_accept.len(), 1);
    let raw_layer1_len = tl_wrap_accept[0]
        .2
        .expect("outer Zstd-3 wrapper must wrap when serialized Layer-1 shrinks >=20%");
    assert!(
        u64::try_from(tl_wrap_accept[0].1).expect("fits u64") * 100 <= raw_layer1_len * 80,
        "outer wrapper disk bytes ({}) must be <= 80% of serialized Layer-1 bytes ({raw_layer1_len})",
        tl_wrap_accept[0].1
    );
    Ok(())
}

/// Builds the R3 outer-wrapper fixtures: `n` random 20-bit `U32`s that
/// Zstd-3 cannot shrink by 20% after packing, and `n` repeated low-entropy
/// 20-bit values that it can.
///
/// # Panics
///
/// Panics if a row index does not fit `u32`.
fn r3_wrap_values(n: usize) -> (Vec<u32>, Vec<u32>) {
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
    (wrap_reject_vals, wrap_accept_vals)
}

/// R3 regression test for FIND-R12-06: the 10% numeric compression gate applies
/// only to the `two_layer_compact` strategy, while Scribe accepts any shrink
/// (`after < before` for non-Pco numeric candidates), and the outer Zstd-3 wrapper keeps its
/// independent 20% shrink gate on serialized Layer-1 bytes.
///
/// # Errors
///
/// Returns an error if batch construction, file open, layout inspection, or
/// scan execution fails.
#[tokio::test]
async fn r3_numeric_gate_applies_only_to_the_two_layer_strategy() -> VortexResult<()> {
    use arrow::array::{RecordBatch, TimestampMicrosecondArray, UInt8Array, UInt32Array};
    use arrow::datatypes::{DataType, Field, Schema};

    use crate::vortex::VortexWriterOptions;

    // Deterministic `UInt8` fixture of 30,720 rows (30 x 1,024 FastLanes blocks,
    // before_nbytes = 30,720; 90% threshold = 27,648). `UInt8` skips Pco, so
    // `BitPacking(bw=7)` + `compress_patches` produces:
    //   packed = 26,880 B, chunk_offsets (30 x u8) = 30 B, each patch = 3 B (u16 + u8).
    // - 246 patches -> 26,880 + 30 + 246*3 = 27,648 B (exact 10.000% shrink -> accept)
    // - 247 patches -> 26,880 + 30 + 247*3 = 27,651 B (9.990% shrink -> reject in two_layer_compact, accept in Scribe)
    let n = 30_720_usize;
    let below_10_vals = patched_u8(n, 247);
    // 3-byte span U32 values (`0..0x00FF_FFFF`, 30,720 * 4 = 122,880 B raw)
    // compress cleanly to 3 B/val under `wyrd.byte_for.v1` (~25% shrink >= 10%).
    let byte_for_accept_vals: Vec<u32> = (0..n)
        .map(|i| {
            let x = u32::try_from(i).expect("fits u32");
            (x.wrapping_mul(2_654_435_761) ^ (x >> 7)) & 0x00FF_FFFF
        })
        .collect();

    // Independent outer wrapper 20% check:
    // - `wrap_reject_u32`: random 20-bit U32s pack cleanly in Layer-1 (~25%
    //   shrink), while Zstd-3 over random packed bytes shrinks <20% -> unwrapped.
    // - `wrap_accept_u32`: repeated low-entropy 20-bit pattern packs in Layer-1
    //   and Zstd-3 over serialized Layer-1 shrinks >=20% -> outer wrapped.
    let (wrap_reject_vals, wrap_accept_vals) = r3_wrap_values(n);

    let ts: Vec<i64> = (0..i64::try_from(n).expect("fits i64"))
        .map(|i| 1_700_000_000_000_000 + i)
        .collect();

    let schema = Arc::new(Schema::new(vec![
        ingested_at_field(),
        Field::new("below_10_u8", DataType::UInt8, false),
        Field::new("exact_10_u32", DataType::UInt32, false),
        Field::new("wrap_reject_u32", DataType::UInt32, false),
        Field::new("wrap_accept_u32", DataType::UInt32, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts.clone()).with_timezone("UTC")),
            Arc::new(UInt8Array::from(below_10_vals.clone())),
            Arc::new(UInt32Array::from(byte_for_accept_vals.clone())),
            Arc::new(UInt32Array::from(wrap_reject_vals.clone())),
            Arc::new(UInt32Array::from(wrap_accept_vals.clone())),
        ],
    )?;

    // 1. Two-layer writer (`two_layer_compact: true`).
    let session = VortexSession::default();
    initialize(&session)?;
    let two_layer_file = write_and_open(
        &session,
        &batch,
        "test-r3-two-layer-gate",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )?;
    assert_r3_two_layer_leaves(&two_layer_file).await?;

    // 2. Scribe control (`two_layer_compact: false`): accepts any shrink
    //    (`after < before`), including the below-10% candidate.
    let scribe_schema = Arc::new(Schema::new(vec![
        ingested_at_field(),
        Field::new("below_10_u8", DataType::UInt8, false),
    ]));
    let scribe_batch = RecordBatch::try_new(
        Arc::clone(&scribe_schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(UInt8Array::from(below_10_vals.clone())),
        ],
    )?;
    let scribe_file = write_and_open(
        &session,
        &scribe_batch,
        "test-r3-scribe-control",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: false,
            ..VortexWriterOptions::default()
        },
    )?;
    let scribe_children = scribe_file.footer().layout().children()?;
    let scribe_below = collect_persisted_flat_leaves(&scribe_file, &scribe_children[1]).await?;
    assert_eq!(scribe_below.len(), 1);
    assert!(
        is_fastlanes_bitpacked(&scribe_below[0].0),
        "Scribe must accept any shrink, including a below-10% non-Pco numeric candidate (got {}, nbytes={})",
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
        &tl_read.apply(&get_item("exact_10_u32", root()))?,
        &PrimitiveArray::from_iter(byte_for_accept_vals).into_array(),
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

/// Recursively checks whether `array` or any descendant carries `encoding_id`.
fn array_tree_contains_encoding(array: &vortex::array::ArrayRef, encoding_id: &str) -> bool {
    if array.encoding_id().as_ref() == encoding_id {
        return true;
    }
    array
        .children()
        .iter()
        .any(|child| array_tree_contains_encoding(child, encoding_id))
}

/// Regression test proving `two_layer_compact: true` excludes Pco on integer
/// columns (like ClickBench `UserID` / `ClientIP`) so hot scans hit
/// FastLanes/RunEnd/Primitive prepared lanes instead of entropy-decoding Pco
/// on every run, while still round-tripping exact values.
///
/// Revert-sensitive: also verifies that `.with_compact().exclude_zstd()`
/// compresses the exact same fixture with `vortex.pco`, so reverting Pco
/// exclusion turns this test red.
///
/// # Errors
///
/// Returns an error if batch construction, file open, layout inspection, or
/// scan execution fails.
#[tokio::test]
async fn two_layer_compact_excludes_pco_on_hot_integer_columns() -> VortexResult<()> {
    use arrow::array::{Int32Array, Int64Array, RecordBatch, TimestampMicrosecondArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use vortex::compressor::BtrBlocksCompressorBuilder;

    use crate::vortex::VortexWriterOptions;

    let n = 32_768_usize;
    let ts: Vec<i64> = (0..i64::try_from(n).expect("fits i64"))
        .map(|i| 1_700_000_000_000_000 + i)
        .collect();
    // Skewed/jittered 64-bit UserIDs and 32-bit ClientIPs where Pco wins
    // under `.with_compact()`.
    let user_ids: Vec<i64> = (0..n)
        .map(|i| {
            let group = (i / 3) as u64;
            let mixed = group
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let jitter = ((i % 7) as u64).wrapping_mul(17);
            i64::try_from((mixed >> 16) + jitter).expect("fits i64")
        })
        .collect();
    let client_ips: Vec<i32> = (0..n)
        .map(|i| {
            let half = u32::try_from(i / 2).expect("fits u32");
            let jitter = u32::try_from(i % 5).expect("fits u32");
            let base = half.wrapping_mul(2_654_435_761) >> 8;
            i32::try_from(base.wrapping_add(jitter)).expect("fits i32")
        })
        .collect();

    let session = VortexSession::default();
    initialize(&session)?;
    let mut exec = session.create_execution_ctx();

    // Revert sensitivity proof: compact without Pco exclusion picks vortex.pco.
    let compact_with_pco = BtrBlocksCompressorBuilder::from_session(&session)
        .with_compact()
        .exclude_zstd()
        .with_numeric_min_shrink_pct(Some(10))
        .build();
    let probe_arr = PrimitiveArray::from_iter(user_ids.clone()).into_array();
    let pco_encoded = compact_with_pco.compress(&probe_arr, &mut exec)?;
    assert!(
        array_tree_contains_encoding(&pco_encoded, "vortex.pco"),
        "fixture must trigger vortex.pco under with_compact() (got {})",
        pco_encoded.display_tree()
    );

    let schema = Arc::new(Schema::new(vec![
        ingested_at_field(),
        Field::new("UserID", DataType::Int64, false),
        Field::new("ClientIP", DataType::Int32, false),
    ]));
    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(TimestampMicrosecondArray::from(ts).with_timezone("UTC")),
            Arc::new(Int64Array::from(user_ids.clone())),
            Arc::new(Int32Array::from(client_ips.clone())),
        ],
    )?;

    let file = write_and_open(
        &session,
        &batch,
        "test-two-layer-no-pco",
        VortexWriterOptions {
            time_column: Some("wyrd_ingested_at"),
            two_layer_compact: true,
            ..VortexWriterOptions::default()
        },
    )?;

    let children = file.footer().layout().children()?;
    for (col_name, col_layout) in [("UserID", &children[1]), ("ClientIP", &children[2])] {
        let leaves = collect_persisted_flat_leaves(&file, col_layout).await?;
        assert!(!leaves.is_empty(), "{col_name} must have persisted leaves");
        for (leaf, _, _) in &leaves {
            assert!(
                !array_tree_contains_encoding(leaf, "vortex.pco"),
                "two_layer_compact must not emit vortex.pco on {col_name} (got {})",
                leaf.display_tree()
            );
        }
    }

    let readback = file.scan()?.into_array_stream()?.read_all().await?;
    assert_arrays_eq(
        &readback.clone().apply(&get_item("UserID", root()))?,
        &PrimitiveArray::from_iter(user_ids).into_array(),
        &mut exec,
    );
    assert_arrays_eq(
        &readback.apply(&get_item("ClientIP", root()))?,
        &PrimitiveArray::from_iter(client_ips).into_array(),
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
    if layout.is::<vortex::layout::layouts::dict::Dict>()
        || layout.is::<vortex::layout::layouts::dict::IndexedDict>()
    {
        return Ok(Some(layout.clone()));
    }
    for child in layout.children()? {
        if let Some(found) = find_dict_layout(&child)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}
