//! Unit tests for Vortex footer and Variant evidence helpers.

use std::sync::Arc;

use arrow::array::{ArrayRef, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Schema};
use iceberg::writer::file_writer::variant_shredding::{VariantLayout, VariantSampler};
use wyrd_spec::DataTenantId;

use super::variant_residual_share;
use crate::vortex::tests::{open, write_sealed};

/// The share of `batch` written through the Bifrost Vortex writer,
/// shredded with `layout`'s Variant layout.
fn share(batch: &RecordBatch, layout: &VariantLayout) -> Option<f64> {
    let shredded = layout.shred(batch).expect("shred");
    let file = open(write_sealed(&shredded, &[], DataTenantId::new_v7()));
    variant_residual_share(file.footer())
}

/// An unshredded column is all residual and a fully shredded one mostly
/// not, whether the Variant is a column or inside a List of Structs.
#[test]
fn residual_share_measures_unshredded_bytes() {
    let json: ArrayRef = Arc::new(StringArray::from_iter_values(
        (0..1_000).map(|row| format!(r#"{{"a":{row},"b":"text {row}"}}"#)),
    ));
    let variant: ArrayRef = parquet_variant_compute::json_to_variant(&json)
        .expect("valid JSON")
        .into();
    let variant = arrow::compute::cast(&variant, &wyrd_types::variant::variant_storage_type())
        .expect("Variant storage");
    let schema = Arc::new(Schema::new(vec![wyrd_types::variant::variant_field(
        "v", true,
    )]));
    let batch = RecordBatch::try_new(Arc::clone(&schema), vec![variant]).expect("batch");

    assert_eq!(share(&batch, &VariantLayout::default()), Some(1.0));

    let policy = crate::parquet::BIFROST_VARIANT_SHREDDING;
    let mut sampler = VariantSampler::new(&schema, policy, 0, &[batch.num_rows()]);
    sampler
        .offer(&batch, &vec![0; batch.num_rows()], 0)
        .expect("sample");
    let shredded = share(&batch, &sampler.layout()).expect("Variant bytes");
    assert!(
        shredded < 0.5,
        "shredded keys leave the residual: {shredded}"
    );

    let attributes = wyrd_types::variant::variant_field("attributes", true);
    let element = Field::new(
        "element",
        DataType::Struct(vec![attributes.clone()].into()),
        true,
    );
    let events = arrow::array::ListArray::new(
        Arc::new(element.clone()),
        arrow::buffer::OffsetBuffer::from_lengths(vec![1; batch.num_rows()]),
        Arc::new(arrow::array::StructArray::new(
            vec![attributes].into(),
            vec![Arc::clone(batch.column(0))],
            None,
        )),
        None,
    );
    let nested = Arc::new(Schema::new(vec![Field::new(
        "events",
        DataType::List(Arc::new(element)),
        true,
    )]));
    let nested_batch =
        RecordBatch::try_new(Arc::clone(&nested), vec![Arc::new(events)]).expect("batch");
    assert_eq!(share(&nested_batch, &VariantLayout::default()), Some(1.0));
    let mut sampler = VariantSampler::new(&nested, policy, 0, &[nested_batch.num_rows()]);
    sampler
        .offer(&nested_batch, &vec![0; nested_batch.num_rows()], 0)
        .expect("sample");
    let nested_share = share(&nested_batch, &sampler.layout()).expect("Variant bytes");
    assert!(
        nested_share < 0.5,
        "nested keys leave the residual: {nested_share}"
    );

    let plain = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("v", DataType::Utf8, true)])),
        vec![Arc::new(StringArray::from(vec![Some("a"), None]))],
    )
    .expect("batch");
    assert_eq!(share(&plain, &VariantLayout::default()), None);
}

fn field_with_id(name: &str, data_type: DataType, nullable: bool, id: i32) -> Field {
    Field::new(name, data_type, nullable).with_metadata(std::collections::HashMap::from([(
        crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
        id.to_string(),
    )]))
}

fn variant_field_with_id(name: &str, nullable: bool, id: i32) -> Field {
    let field = wyrd_types::variant::variant_field(name, nullable);
    let mut metadata = field.metadata().clone();
    metadata.insert(
        crate::tables::fields::PARQUET_FIELD_ID.to_owned(),
        id.to_string(),
    );
    field.with_metadata(metadata)
}

/// Builds a four-row batch with nullable nested structs, an all-null
/// struct, and a nullable Variant. Row 1's `resource` is NULL over extreme
/// hidden child values, so unmasked ancestor nulls would leak into bounds.
///
/// # Panics
/// Panics when the fixture JSON, Variant cast, or batch cannot be built.
fn nested_struct_and_variant_batch() -> (Arc<Schema>, RecordBatch) {
    use arrow::array::{BinaryArray, Int64Array, StructArray};
    use arrow::buffer::NullBuffer;
    use arrow::datatypes::Fields;

    let nested_fields = Fields::from(vec![
        field_with_id("tag", DataType::Binary, true, 6),
        field_with_id("wide", DataType::Binary, true, 7),
    ]);
    let resource_fields = Fields::from(vec![
        field_with_id("service", DataType::Utf8, true, 3),
        field_with_id("rank", DataType::Int64, false, 4),
        field_with_id("nested", DataType::Struct(nested_fields.clone()), true, 5),
    ]);
    let all_null_fields = Fields::from(vec![field_with_id("x", DataType::Int64, false, 9)]);
    let schema = Arc::new(Schema::new(vec![
        field_with_id("id", DataType::Int64, false, 1),
        field_with_id(
            "resource",
            DataType::Struct(resource_fields.clone()),
            true,
            2,
        ),
        field_with_id(
            "all_null",
            DataType::Struct(all_null_fields.clone()),
            true,
            8,
        ),
        variant_field_with_id("doc", true, 10),
    ]));

    // Row 1 has `resource = NULL`; its hidden child values are deliberately
    // extreme so any failure to mask ancestor-null rows would leak into
    // bounds or under-report null counts.
    let ids: ArrayRef = Arc::new(Int64Array::from(vec![10, 20, 30, 40]));
    let service: ArrayRef = Arc::new(StringArray::from(vec![
        Some("beta"),
        Some("aaa-hidden"),
        None,
        Some("delta"),
    ]));
    let rank: ArrayRef = Arc::new(Int64Array::from(vec![100, i64::MIN, 200, 300]));
    let long_a = vec![b'a'; 80];
    let long_z = vec![b'z'; 80];
    let tag: ArrayRef = Arc::new(BinaryArray::from(vec![
        Some(b"k1".as_slice()),
        Some(b"k0".as_slice()),
        Some(b"k9".as_slice()),
        Some(b"k2".as_slice()),
    ]));
    let wide: ArrayRef = Arc::new(BinaryArray::from(vec![
        Some(long_a.as_slice()),
        Some(long_z.as_slice()),
        None,
        Some(long_z.as_slice()),
    ]));
    let nested: ArrayRef = Arc::new(StructArray::new(
        nested_fields,
        vec![tag, wide],
        Some(NullBuffer::from(vec![true, true, false, true])),
    ));
    let resource: ArrayRef = Arc::new(StructArray::new(
        resource_fields,
        vec![service, rank, nested],
        Some(NullBuffer::from(vec![true, false, true, true])),
    ));
    let all_null: ArrayRef = Arc::new(StructArray::new(
        all_null_fields,
        vec![Arc::new(Int64Array::from(vec![1, 2, 3, 4])) as ArrayRef],
        Some(NullBuffer::new_null(4)),
    ));
    let json: ArrayRef = Arc::new(StringArray::from(vec![
        Some(r#"{"a":1}"#),
        None,
        Some(r#"{"a":2}"#),
        None,
    ]));
    let variant: ArrayRef = parquet_variant_compute::json_to_variant(&json)
        .expect("valid JSON")
        .into();
    let doc = arrow::compute::cast(&variant, &wyrd_types::variant::variant_storage_type())
        .expect("Variant storage");

    let batch = RecordBatch::try_new(Arc::clone(&schema), vec![ids, resource, all_null, doc])
        .expect("batch");
    (schema, batch)
}

/// A Vortex file with nullable structs (including nested structs and an
/// all-null struct) and a nullable Variant exports Iceberg manifest counts,
/// null counts, bounds, and column-size keys matching Parquet's
/// `parquet_to_data_file_builder`, while preserving exact per-leaf
/// uncompressed sizes.
#[test]
fn nested_struct_and_variant_data_file_matches_parquet() {
    use std::collections::BTreeSet;

    use super::{column_bytes, iceberg_data_file, row_bytes};

    let (schema, batch) = nested_struct_and_variant_batch();

    // Arm C: Parquet reference via iceberg-rust's ParquetWriter::parquet_to_data_file_builder.
    let parquet_df = parquet_reference_data_file(&schema, &batch);

    // Arm B: Bifrost Vortex writer + evidence::iceberg_data_file.
    let vortex_bytes = write_sealed(&batch, &[], DataTenantId::new_v7());
    let vortex_len = u64::try_from(vortex_bytes.len()).expect("len");
    let file = open(vortex_bytes);
    let vortex_df = iceberg_data_file(&schema, file.footer(), "memory://ref.vortex", vortex_len)
        .expect("vortex data file");

    assert_eq!(vortex_df.record_count(), parquet_df.record_count());
    assert_eq!(vortex_df.value_counts(), parquet_df.value_counts());
    assert_eq!(
        vortex_df.null_value_counts(),
        parquet_df.null_value_counts()
    );
    assert_eq!(vortex_df.lower_bounds(), parquet_df.lower_bounds());
    assert_eq!(vortex_df.upper_bounds(), parquet_df.upper_bounds());

    let vortex_size_keys: BTreeSet<_> = vortex_df.column_sizes().keys().copied().collect();
    let parquet_size_keys: BTreeSet<_> = parquet_df.column_sizes().keys().copied().collect();
    assert_eq!(vortex_size_keys, parquet_size_keys);
    for (&id, &size) in vortex_df.column_sizes() {
        assert!(size > 0, "field {id} reported zero compressed size");
    }

    // Variant must never export bounds, and must export counts/nulls.
    assert!(!vortex_df.lower_bounds().contains_key(&10));
    assert!(!vortex_df.upper_bounds().contains_key(&10));
    assert_eq!(vortex_df.value_counts().get(&10), Some(&4));
    assert_eq!(vortex_df.null_value_counts().get(&10), Some(&2));

    // Exact per-leaf uncompressed sizes remain populated for scan_sizing.
    for col in ["id", "resource", "all_null", "doc"] {
        assert!(
            column_bytes(file.footer(), |name| name == col) > 0,
            "column {col} lost uncompressed bytes"
        );
    }
    assert!(row_bytes(file.footer(), &schema, None) > 0);
}

/// Builds the Parquet reference Iceberg data file for `batch` through
/// iceberg-rust's `ParquetWriter::parquet_to_data_file_builder`.
///
/// # Panics
/// Panics when the batch cannot be written to Parquet or its Iceberg schema
/// or data file cannot be built.
fn parquet_reference_data_file(
    schema: &Arc<Schema>,
    batch: &RecordBatch,
) -> iceberg::spec::DataFile {
    use iceberg::writer::file_writer::ParquetWriter;
    use parquet::arrow::ArrowWriter;
    use parquet::file::properties::{EnabledStatistics, WriterProperties};

    let mut parquet_bytes = Vec::new();
    let props = WriterProperties::builder()
        .set_statistics_enabled(EnabledStatistics::Chunk)
        .build();
    let mut pw = ArrowWriter::try_new(&mut parquet_bytes, Arc::clone(schema), Some(props))
        .expect("parquet writer");
    pw.write(batch).expect("parquet write");
    let parquet_meta = pw.close().expect("parquet close");
    let iceberg_schema =
        Arc::new(crate::tables::iceberg_schema_for(schema).expect("iceberg schema"));
    ParquetWriter::parquet_to_data_file_builder(
        iceberg_schema,
        Arc::new(parquet_meta),
        parquet_bytes.len(),
        "memory://ref.parquet".to_owned(),
        std::collections::HashMap::new(),
    )
    .expect("parquet data file builder")
    .build()
    .expect("parquet data file")
}

fn compare_vortex_and_parquet_data_file(
    schema: &Arc<Schema>,
    batch: &RecordBatch,
) -> (iceberg::spec::DataFile, iceberg::spec::DataFile) {
    use std::collections::BTreeSet;

    use super::iceberg_data_file;

    let parquet_df = parquet_reference_data_file(schema, batch);

    let vortex_bytes = write_sealed(batch, &[], DataTenantId::new_v7());
    let vortex_len = u64::try_from(vortex_bytes.len()).expect("len");
    let file = open(vortex_bytes);
    let vortex_df = iceberg_data_file(schema, file.footer(), "memory://ref.vortex", vortex_len)
        .expect("vortex data file");

    assert_eq!(vortex_df.record_count(), parquet_df.record_count());
    let vortex_size_keys: BTreeSet<_> = vortex_df.column_sizes().keys().copied().collect();
    let parquet_size_keys: BTreeSet<_> = parquet_df.column_sizes().keys().copied().collect();
    assert_eq!(
        vortex_size_keys, parquet_size_keys,
        "column_sizes keys differ"
    );
    for (&id, &size) in vortex_df.column_sizes() {
        assert!(size > 0, "field {id} reported zero compressed size");
    }
    assert_eq!(
        vortex_df.value_counts(),
        parquet_df.value_counts(),
        "value_counts differ"
    );
    assert_eq!(
        vortex_df.null_value_counts(),
        parquet_df.null_value_counts(),
        "null_value_counts differ"
    );
    assert_eq!(
        vortex_df.lower_bounds(),
        parquet_df.lower_bounds(),
        "lower_bounds differ"
    );
    assert_eq!(
        vortex_df.upper_bounds(),
        parquet_df.upper_bounds(),
        "upper_bounds differ"
    );
    (vortex_df, parquet_df)
}

#[test]
fn variant_inside_nullable_struct_matches_parquet() {
    use arrow::array::{Int64Array, StructArray};
    use arrow::buffer::NullBuffer;
    use arrow::datatypes::Fields;

    let make_variant = |values: Vec<Option<&str>>| -> ArrayRef {
        let json: ArrayRef = Arc::new(StringArray::from(values));
        let variant: ArrayRef = parquet_variant_compute::json_to_variant(&json)
            .expect("valid JSON")
            .into();
        arrow::compute::cast(&variant, &wyrd_types::variant::variant_storage_type())
            .expect("Variant storage")
    };

    let wrapper_fields = Fields::from(vec![
        variant_field_with_id("nullable_v", true, 3),
        variant_field_with_id("required_v", false, 4),
    ]);
    let schema = Arc::new(Schema::new(vec![
        field_with_id("id", DataType::Int64, false, 1),
        field_with_id("wrapper", DataType::Struct(wrapper_fields.clone()), true, 2),
    ]));

    // Row 0: struct valid, nullable_v valid, required_v valid
    // Row 1: struct NULL, nullable_v valid (hidden), required_v valid (hidden)
    // Row 2: struct valid, nullable_v NULL, required_v valid
    // Row 3: struct NULL, nullable_v NULL, required_v valid (hidden)
    let ids: ArrayRef = Arc::new(Int64Array::from(vec![1, 2, 3, 4]));
    let nullable_v = make_variant(vec![Some(r#"{"a":1}"#), Some(r#"{"a":2}"#), None, None]);
    let required_v = make_variant(vec![
        Some(r#"{"b":1}"#),
        Some(r#"{"b":2}"#),
        Some(r#"{"b":3}"#),
        Some(r#"{"b":4}"#),
    ]);
    let wrapper: ArrayRef = Arc::new(StructArray::new(
        wrapper_fields,
        vec![nullable_v, required_v],
        Some(NullBuffer::from(vec![true, false, true, false])),
    ));
    let batch = RecordBatch::try_new(Arc::clone(&schema), vec![ids, wrapper]).expect("batch");

    let (vortex_df, _) = compare_vortex_and_parquet_data_file(&schema, &batch);
    assert_eq!(vortex_df.null_value_counts().get(&3), Some(&3));
    assert_eq!(vortex_df.null_value_counts().get(&4), Some(&2));
    assert!(!vortex_df.lower_bounds().contains_key(&3));
    assert!(!vortex_df.upper_bounds().contains_key(&3));
    assert!(!vortex_df.lower_bounds().contains_key(&4));
    assert!(!vortex_df.upper_bounds().contains_key(&4));
}

#[test]
fn utf8_exact_and_truncated_bounds_match_parquet() {
    let schema = Arc::new(Schema::new(vec![
        field_with_id("short_s", DataType::Utf8, true, 1),
        field_with_id("exact64_s", DataType::Utf8, true, 2),
        field_with_id("long_ascii_s", DataType::Utf8, true, 3),
        field_with_id("long_multibyte_s", DataType::Utf8, true, 4),
        field_with_id("mixed_s", DataType::Utf8, true, 5),
    ]));

    let exact64_a = "a".repeat(64);
    let exact64_z = "z".repeat(64);
    let long_a = "a".repeat(80);
    let long_z = "z".repeat(80);
    // 62 ASCII bytes + 3-byte UTF-8 char '€' = 65 bytes; truncating at 64 bytes
    // cuts on a char boundary to 62 bytes (< 64), so length alone cannot prove exactness.
    let mb_a = format!("{}€", "a".repeat(62));
    let mb_z = format!("{}€", "z".repeat(62));

    let batch = RecordBatch::try_new(
        Arc::clone(&schema),
        vec![
            Arc::new(StringArray::from(vec![Some("alpha"), None, Some("omega")])) as ArrayRef,
            Arc::new(StringArray::from(vec![
                Some(exact64_a.as_str()),
                Some(exact64_z.as_str()),
                None,
            ])) as ArrayRef,
            Arc::new(StringArray::from(vec![
                Some(long_a.as_str()),
                Some(long_z.as_str()),
                None,
            ])) as ArrayRef,
            Arc::new(StringArray::from(vec![
                Some(mb_a.as_str()),
                Some(mb_z.as_str()),
                None,
            ])) as ArrayRef,
            // Min is short (exact), max is >64 bytes (truncated).
            Arc::new(StringArray::from(vec![
                Some("aaa"),
                Some(long_z.as_str()),
                None,
            ])) as ArrayRef,
        ],
    )
    .expect("batch");

    let (vortex_df, _) = compare_vortex_and_parquet_data_file(&schema, &batch);
    assert!(vortex_df.lower_bounds().contains_key(&1));
    assert!(vortex_df.upper_bounds().contains_key(&1));
    assert!(vortex_df.lower_bounds().contains_key(&2));
    assert!(vortex_df.upper_bounds().contains_key(&2));
    assert!(!vortex_df.lower_bounds().contains_key(&3));
    assert!(!vortex_df.upper_bounds().contains_key(&3));
    assert!(!vortex_df.lower_bounds().contains_key(&4));
    assert!(!vortex_df.upper_bounds().contains_key(&4));
    assert!(vortex_df.lower_bounds().contains_key(&5));
    assert!(!vortex_df.upper_bounds().contains_key(&5));
}

/// `compressed_column_bytes` sums only the selected columns' segment bytes
/// and is strictly smaller than uncompressed `column_bytes` on compressible
/// long-text columns.
///
/// # Panics
///
/// Panics if the fixture batch cannot be constructed or any byte-size
/// assertion fails.
#[test]
fn compressed_column_bytes_projects_selected_columns_only() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("url", DataType::Utf8, false),
    ]));
    let ids: ArrayRef = Arc::new(arrow::array::Int64Array::from_iter_values(0..2_048));
    let urls: ArrayRef = Arc::new(StringArray::from_iter_values((0..2_048).map(|idx| {
        format!(
            "https://example.com/analytics/page/{}/{idx}/repeated-path-segment-for-compression",
            idx % 16
        )
    })));
    let batch = RecordBatch::try_new(schema, vec![ids, urls]).expect("batch");
    let file = open(write_sealed(&batch, &[], DataTenantId::new_v7()));

    let id_compressed = super::compressed_column_bytes(file.footer(), |name| name == "id");
    let url_compressed = super::compressed_column_bytes(file.footer(), |name| name == "url");
    let all_compressed = super::compressed_column_bytes(file.footer(), |_| true);
    let url_uncompressed = super::column_bytes(file.footer(), |name| name == "url");

    assert!(id_compressed > 0);
    assert!(url_compressed > 0);
    assert_eq!(id_compressed + url_compressed, all_compressed);
    assert!(
        url_compressed < url_uncompressed,
        "compressed url bytes ({url_compressed}) must be smaller than uncompressed ({url_uncompressed})"
    );
}

/// `VortexFileSizingSummary::estimated_heap_bytes` accurately counts
/// boxed slices once and each distinct `Arc<str>` allocation (two-word
/// refcount header + string bytes rounded up to `usize` alignment) once,
/// without double-counting shared Bloom/Variant name references or
/// `size_of::<VortexFileSizingSummary>()`.
///
/// # Panics
///
/// Panics if constructing the wide schema batch fails or if the reported
/// heap bytes disagree with the independently calculated layout.
#[test]
fn sizing_summary_estimated_heap_bytes_counts_wide_schema_and_shared_arcs_once() {
    use arrow::array::Int64Array;

    let make_variant = |values: Vec<Option<&str>>| -> ArrayRef {
        let json: ArrayRef = Arc::new(StringArray::from(values));
        let variant: ArrayRef = parquet_variant_compute::json_to_variant(&json)
            .expect("valid JSON")
            .into();
        arrow::compute::cast(&variant, &wyrd_types::variant::variant_storage_type())
            .expect("Variant storage")
    };

    // 64 columns with varying name lengths (exercising every alignment
    // remainder mod size_of::<usize>()), plus one Bloom column and one
    // Variant column whose Arc<str> names are shared with `columns`.
    let mut fields = Vec::with_capacity(64);
    let mut arrays: Vec<ArrayRef> = Vec::with_capacity(64);
    fields.push(field_with_id("bloom_trace_id", DataType::Utf8, false, 1));
    arrays.push(Arc::new(StringArray::from(vec!["t1", "t2"])) as ArrayRef);
    fields.push(variant_field_with_id("variant_attrs", true, 2));
    arrays.push(make_variant(vec![Some(r#"{"k":1}"#), Some(r#"{"k":2}"#)]));
    for idx in 2..64_usize {
        let suffix = "x".repeat(idx % 9);
        let name = format!("c{idx}_{suffix}");
        fields.push(field_with_id(
            &name,
            DataType::Int64,
            false,
            i32::try_from(idx + 1).expect("id"),
        ));
        arrays.push(Arc::new(Int64Array::from(vec![1, 2])) as ArrayRef);
    }
    let schema = Arc::new(Schema::new(fields));
    let batch = RecordBatch::try_new(Arc::clone(&schema), arrays).expect("wide batch");
    let file = open(write_sealed(
        &batch,
        &["bloom_trace_id"],
        DataTenantId::new_v7(),
    ));
    let summary = super::VortexFileSizingSummary::from_footer(file.footer());

    // Independently calculate heap allocation layout.
    let word = std::mem::size_of::<usize>();
    let align = std::mem::align_of::<usize>();
    let align_up = |n: usize| -> usize { n.div_ceil(align) * align };

    let expected_columns_slice = 64 * std::mem::size_of::<(Arc<str>, u64, u64)>();
    let expected_bloom_slice = std::mem::size_of::<Arc<str>>();
    let expected_variant_slice = std::mem::size_of::<Arc<str>>();
    let expected_arc_allocs: usize = schema
        .fields()
        .iter()
        .map(|f| align_up(2 * word + f.name().len()))
        .sum();
    let expected_total = expected_columns_slice
        + expected_bloom_slice
        + expected_variant_slice
        + expected_arc_allocs;

    assert_eq!(
        summary.estimated_heap_bytes(),
        expected_total,
        "estimated_heap_bytes must count boxed slices once and each distinct Arc<str> (with 2-word header + alignment) once without size_of::<Self>()"
    );
}

/// Schema of the `id` / `tag` zoned-span fixtures.
fn id_tag_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        field_with_id("id", DataType::Int64, false, 1),
        field_with_id("tag", DataType::Utf8, false, 2),
    ]))
}

/// `len` rows of `id = start..start + len` with `tag = "v{id}"`.
///
/// # Panics
/// Panics when the batch does not match `schema`.
fn id_tag_batch(schema: &Arc<Schema>, start: i64, len: i64) -> RecordBatch {
    use arrow::array::Int64Array;

    RecordBatch::try_new(
        Arc::clone(schema),
        vec![
            Arc::new(Int64Array::from_iter_values(start..(start + len))) as ArrayRef,
            Arc::new(StringArray::from_iter_values(
                (start..(start + len)).map(|i| format!("v{i}")),
            )) as ArrayRef,
        ],
    )
    .expect("batch")
}

/// Writes a `Chunked(Zoned, Zoned)` file of two unequal chunks (12 rows
/// from `id = 0`, 7 rows from `id = 100`), each a single 1,024-row zone.
///
/// # Panics
/// Panics when the chunks cannot be imported or the file cannot be written.
async fn write_multi_chunk_zoned_file(
    session: &vortex::session::VortexSession,
    schema: &Arc<Schema>,
) -> Vec<u8> {
    use vortex::array::IntoArray as _;
    use vortex::array::arrays::ChunkedArray;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::layout::LayoutStrategy;
    use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::table::TableStrategy;
    use vortex::layout::layouts::zoned::writer::{ZonedLayoutOptions, ZonedStrategy};

    let make_batch = |start: i64, len: i64| id_tag_batch(schema, start, len);
    let chunk0 = session
        .arrow()
        .from_arrow_record_batch(make_batch(0, 12), schema)
        .expect("chunk0");
    let chunk1 = session
        .arrow()
        .from_arrow_record_batch(make_batch(100, 7), schema)
        .expect("chunk1");
    let dtype = chunk0.dtype().clone();
    let chunked = ChunkedArray::try_new(vec![chunk0, chunk1], dtype)
        .expect("chunked")
        .into_array();

    let zoned = ZonedStrategy::new(
        FlatLayoutStrategy::default(),
        FlatLayoutStrategy::default(),
        ZonedLayoutOptions {
            block_size: std::num::NonZeroUsize::new(1024).expect("nonzero"),
            ..ZonedLayoutOptions::default()
        },
    );
    let col_strategy: Arc<dyn LayoutStrategy> = Arc::new(ChunkedLayoutStrategy::new(zoned));
    let strategy = TableStrategy::new(Arc::clone(&col_strategy), col_strategy);
    let mut bytes = Vec::new();
    session
        .write_options()
        .with_strategy(Arc::new(strategy))
        .write(&mut bytes, chunked.to_array_stream())
        .await
        .expect("write multi-chunk zoned file");
    bytes
}

#[tokio::test]
async fn visit_and_count_zoned_spans_multi_chunk_bloom_and_rejection() {
    use vortex::VortexSessionDefault as _;
    use vortex::arrow::ArrowSessionExt as _;
    use vortex::file::WriteOptionsSessionExt as _;
    use vortex::layout::layouts::chunked::ChunkedLayout;
    use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
    use vortex::layout::layouts::table::TableStrategy;
    use vortex::layout::{LayoutStrategy, layout_children};
    use vortex::session::VortexSession;

    let schema = id_tag_schema();
    let make_batch = |start: i64, len: i64| id_tag_batch(&schema, start, len);

    // 1. Multi-chunk `Chunked(Zoned, Zoned)` with unequal chunk sizes.
    let session = VortexSession::default();
    let bytes = write_multi_chunk_zoned_file(&session, &schema).await;
    let multi_file = open(bytes);
    let id_col = multi_file
        .footer()
        .layout()
        .slot(1)
        .expect("slot 1")
        .expect("id column layout");

    assert_eq!(super::count_zoned_spans(&id_col), Some((2, 2)));
    let mut collected = Vec::new();
    assert!(super::visit_zoned_spans(&id_col, |span| {
        collected.push((span.row_offset, span.row_count, span.nzones, span.zone_len));
        true
    }));
    assert_eq!(collected, vec![(0, 12, 1, 1024), (12, 7, 1, 1024)]);

    // Async walker must visit the exact same spans in order.
    let mut async_collected: Vec<(u64, u64, usize, usize)> = Vec::new();
    let async_ok: Result<bool, ()> =
        super::visit_zoned_spans_async(&id_col, &mut async_collected, &|out, span| {
            out.push((span.row_offset, span.row_count, span.nzones, span.zone_len));
            Box::pin(async { Ok(true) })
        })
        .await;
    assert_eq!(async_ok, Ok(true));
    assert_eq!(async_collected, collected);

    // 2. Bloom wrapper around Zoned column must descend slot 0 cleanly.
    let bloom_batch = make_batch(0, 16);
    let bloom_file = open(write_sealed(&bloom_batch, &["tag"], DataTenantId::new_v7()));
    let tag_col = bloom_file
        .footer()
        .layout()
        .slot(2)
        .expect("slot 2")
        .expect("tag column layout");
    let (bloom_spans, bloom_zones) =
        super::count_zoned_spans(&tag_col).expect("Bloom(Zoned) must be accepted");
    assert!(bloom_spans >= 1 && bloom_zones >= 1);
    let mut bloom_rows = 0_u64;
    assert!(super::visit_zoned_spans(&tag_col, |span| {
        assert_eq!(span.row_offset, bloom_rows);
        bloom_rows += span.row_count;
        true
    }));
    assert_eq!(bloom_rows, 16);

    // 3. Non-zoned (`Flat`) layout must be rejected.
    let flat_col_strategy: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
    let flat_strategy = TableStrategy::new(Arc::clone(&flat_col_strategy), flat_col_strategy);
    let flat_arr = session
        .arrow()
        .from_arrow_record_batch(make_batch(0, 8), &schema)
        .expect("flat_arr");
    let mut flat_bytes = Vec::new();
    session
        .write_options()
        .with_strategy(Arc::new(flat_strategy))
        .write(&mut flat_bytes, flat_arr.to_array_stream())
        .await
        .expect("write flat file");
    let flat_file = open(flat_bytes);
    let flat_id_col = flat_file
        .footer()
        .layout()
        .slot(1)
        .expect("slot 1")
        .expect("flat id layout");
    assert_eq!(super::count_zoned_spans(&flat_id_col), None);
    assert!(!super::visit_zoned_spans(&flat_id_col, |_| true));

    // 4. Mixed `Chunked(Zoned, Flat)` where one branch lacks `Zoned`
    //    coverage must be rejected instead of dropping chunks.
    let zoned_child = id_col.slot(0).expect("chunk 0").expect("zoned chunk 0");
    let mixed_chunked = ChunkedLayout::new(
        zoned_child.row_count() + flat_id_col.row_count(),
        zoned_child.dtype().clone(),
        layout_children(vec![zoned_child, flat_id_col]),
    )
    .into_layout();
    assert_eq!(super::count_zoned_spans(&mixed_chunked), None);
    assert!(!super::visit_zoned_spans(&mixed_chunked, |_| true));
}
