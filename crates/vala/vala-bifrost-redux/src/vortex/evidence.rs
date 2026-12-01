//! What a sealed Bifrost Vortex footer proves about its rows.
//!
//! A Vortex object has no row groups. Its footer records, per column, the
//! exact aggregates the writer accumulated over every row; this module reads
//! them back as the object's time interval and its Iceberg `DataFile`
//! metrics. Counts and the time interval are exact; a variable-width column's
//! bounds are the footer's truncated bounds, which still enclose every value,
//! as a Parquet footer's truncated statistics do.

use std::collections::HashMap;

use arrow::datatypes::Schema;
use iceberg::spec::{
    DataContentType, DataFile, DataFileBuilder, DataFileFormat, Datum, PrimitiveType, Struct, Type,
};
use num_traits::ToPrimitive;
use vortex::array::scalar::Scalar;
use vortex::dtype::FieldPath;
use vortex::expr::stats::{Precision, Stat};
use vortex::file::Footer;
use vortex::layout::LayoutRef;

use super::VortexFormatError;
use super::bloom::WyrdBloom;
use super::variant::{VariantBytes, WyrdVariant};

/// Value of `stat` the footer records for top-level `column`, if any, and
/// whether it is exact.
fn stat(footer: &Footer, column: &str, stat: Stat) -> Option<(Scalar, bool)> {
    let (aggregates, _) = footer
        .statistics()?
        .get_by_path(&FieldPath::from_name(column))?;
    match aggregates.get(&stat.aggregate_fn()?) {
        Precision::Exact(value) => Some((value, true)),
        Precision::Inexact(value) => Some((value, false)),
        Precision::Absent => None,
    }
}

/// Exact value of `stat` the footer records for top-level `column`, if any.
fn exact_stat(footer: &Footer, column: &str, kind: Stat) -> Option<Scalar> {
    stat(footer, column, kind).and_then(|(value, exact)| exact.then_some(value))
}

/// `scalar` as a signed 64-bit integer, through an extension's storage.
fn scalar_i64(scalar: &Scalar) -> Option<i64> {
    let storage = scalar
        .as_extension_opt()
        .map_or_else(|| scalar.clone(), |extension| extension.to_storage_scalar());
    storage.as_primitive_opt()?.typed_value::<i64>()
}

/// Exact inclusive interval of top-level `time_column`, in its stored unit.
///
/// `None` when the footer records no exact minimum and maximum for it, which
/// happens only when every value is null.
#[must_use]
pub fn time_interval(footer: &Footer, time_column: &str) -> Option<(i64, i64)> {
    let min = scalar_i64(&exact_stat(footer, time_column, Stat::Min)?)?;
    let max = scalar_i64(&exact_stat(footer, time_column, Stat::Max)?)?;
    Some((min, max))
}

/// `scalar` as an Iceberg bound of `primitive`, for the types Bifrost bounds.
///
/// A binary or fixed-size bound is projected only when `exact`, as Iceberg's
/// Parquet metrics take a byte-array bound only from exact statistics; a fixed
/// bound must also have the type's length.
fn bound(primitive: &PrimitiveType, scalar: &Scalar, exact: bool) -> Option<Datum> {
    let storage = scalar
        .as_extension_opt()
        .map_or_else(|| scalar.clone(), |extension| extension.to_storage_scalar());
    let value = || storage.as_primitive_opt();
    Some(match primitive {
        PrimitiveType::Boolean => Datum::bool(storage.as_bool_opt()?.value()?),
        PrimitiveType::Int => Datum::int(value()?.typed_value::<i32>()?),
        PrimitiveType::Date => Datum::date(value()?.typed_value::<i32>()?),
        PrimitiveType::Long => Datum::long(value()?.typed_value::<i64>()?),
        PrimitiveType::Float => Datum::float(value()?.typed_value::<f32>()?),
        PrimitiveType::Double => Datum::double(value()?.typed_value::<f64>()?),
        PrimitiveType::Timestamp => Datum::timestamp_micros(value()?.typed_value::<i64>()?),
        PrimitiveType::Timestamptz => Datum::timestamptz_micros(value()?.typed_value::<i64>()?),
        PrimitiveType::TimestampNs => Datum::timestamp_nanos(value()?.typed_value::<i64>()?),
        PrimitiveType::TimestamptzNs => Datum::timestamptz_nanos(value()?.typed_value::<i64>()?),
        PrimitiveType::String => Datum::string(storage.as_utf8_opt()?.value()?.as_str()),
        PrimitiveType::Binary if exact => Datum::binary(storage.as_binary_opt()?.value()?.to_vec()),
        PrimitiveType::Fixed(len) if exact => {
            let bytes = storage.as_binary_opt()?.value()?;
            if u64::try_from(bytes.len()).ok()? != *len {
                return None;
            }
            Datum::fixed(bytes.to_vec())
        }
        _ => return None,
    })
}

/// The Iceberg `DataFile` of one sealed object at `object_identity`.
///
/// Every top-level primitive column of `schema` reports its compressed size,
/// its value count (the object's rows, nulls included), its exact null count
/// and the bounds the footer records for it. Nested columns report
/// nothing, and no column reports NaN counts. A Vortex object has no row
/// groups, so the file carries no split offsets. The partition is empty:
/// publication binds the object's partition.
///
/// # Errors
///
/// Returns [`VortexFormatError::Seal`] when `schema` has no Iceberg
/// projection, the footer's field sizes cannot be attributed, or the builder
/// refuses the assembled file.
pub fn iceberg_data_file(
    schema: &Schema,
    footer: &Footer,
    object_identity: &str,
    file_size: u64,
) -> Result<DataFile, VortexFormatError> {
    let iceberg = crate::tables::iceberg_schema_for(schema)
        .map_err(|error| VortexFormatError::Seal(format!("no Iceberg projection: {error}")))?;
    let sizes = footer.compressed_field_sizes()?;
    let rows = footer.row_count();
    let mut column_sizes = HashMap::new();
    let mut value_counts = HashMap::new();
    let mut null_value_counts = HashMap::new();
    let mut lower_bounds = HashMap::new();
    let mut upper_bounds = HashMap::new();
    for field in iceberg.as_struct().fields() {
        let Type::Primitive(primitive) = field.field_type.as_ref() else {
            continue;
        };
        if let Some(size) = sizes.get(&FieldPath::from_name(field.name.as_str())) {
            column_sizes.insert(field.id, size);
        }
        value_counts.insert(field.id, rows);
        if let Some(nulls) = exact_stat(footer, &field.name, Stat::NullCount)
            .and_then(|count| count.as_primitive_opt()?.typed_value::<u64>())
        {
            null_value_counts.insert(field.id, nulls);
        }
        if let Some(min) = stat(footer, &field.name, Stat::Min)
            .and_then(|(scalar, exact)| bound(primitive, &scalar, exact))
        {
            lower_bounds.insert(field.id, min);
        }
        if let Some(max) = stat(footer, &field.name, Stat::Max)
            .and_then(|(scalar, exact)| bound(primitive, &scalar, exact))
        {
            upper_bounds.insert(field.id, max);
        }
    }
    let mut builder = DataFileBuilder::default();
    builder
        .content(DataContentType::Data)
        .file_path(object_identity.to_owned())
        .file_format(DataFileFormat::Vortex)
        .partition(Struct::empty())
        .record_count(rows)
        .file_size_in_bytes(file_size)
        .column_sizes(column_sizes)
        .value_counts(value_counts)
        .null_value_counts(null_value_counts)
        .lower_bounds(lower_bounds)
        .upper_bounds(upper_bounds)
        .split_offsets(None);
    builder
        .build()
        .map_err(|error| VortexFormatError::Seal(format!("no Iceberg data file: {error}")))
}

/// The field names of `path` from the top-level column down.
pub(crate) fn field_names(path: &FieldPath) -> Vec<&str> {
    path.parts()
        .iter()
        .map(|field| field.as_name().unwrap_or_default())
        .collect()
}

/// Exact uncompressed bytes of every leaf the footer records statistics for,
/// keyed by the leaf's field names from the top-level column down, plus one
/// entry per Variant layout keyed by its top-level column alone.
///
/// A leaf is an entry no other entry lies beneath; a nested struct's own
/// trailing entry is therefore never counted beside its children. A leaf
/// without an exact uncompressed size is left out. File statistics hold
/// nothing for a Variant, at any depth, so its column total comes from the
/// [`VariantBytes`] its `wyrd.variant.v1` layout records instead.
fn leaf_sizes(footer: &Footer) -> Vec<(Vec<&str>, u64)> {
    let mut sizes: Vec<(Vec<&str>, u64)> = variant_bytes(footer)
        .into_iter()
        .map(|(column, bytes)| (vec![column], bytes.total))
        .collect();
    let Some(statistics) = footer.statistics() else {
        return sizes;
    };
    let paths = statistics.paths();
    let requested = Stat::UncompressedSizeInBytes.aggregate_fn();
    sizes.extend(
        paths
            .iter()
            .enumerate()
            .filter(|(_, path)| {
                !paths.iter().any(|other| {
                    other.parts().len() > path.parts().len()
                        && other.parts().starts_with(path.parts())
                })
            })
            .filter_map(|(index, path)| {
                let (aggregates, _) = statistics.get(index);
                let size = match aggregates.get(requested.as_ref()?) {
                    Precision::Exact(size) => size.as_primitive_opt()?.typed_value::<u64>()?,
                    Precision::Inexact(_) | Precision::Absent => return None,
                };
                Some((field_names(path), size))
            }),
    );
    sizes
}

/// The [`VariantBytes`] of every `wyrd.variant.v1` layout in the footer, at
/// any Struct or List depth, with the top-level column it lies beneath.
fn variant_bytes(footer: &Footer) -> Vec<(&str, VariantBytes)> {
    fn collect(layout: &LayoutRef, bytes: &mut VariantBytes) {
        if let Some(variant) = layout.as_opt::<WyrdVariant>() {
            bytes.add(variant.data().bytes());
            return;
        }
        // A child that cannot be read here fails the scan that needs it; this
        // metric only counts what it can see.
        for child in layout.children().into_iter().flatten() {
            collect(&child, bytes);
        }
    }
    let root = footer.layout();
    let Ok(children) = root.children() else {
        return Vec::new();
    };
    let names = footer
        .dtype()
        .as_struct_fields_opt()
        .map(|fields| fields.names().iter().collect::<Vec<_>>())
        .unwrap_or_default();
    names
        .into_iter()
        .zip(children)
        .filter_map(|(name, child)| {
            let mut bytes = VariantBytes::default();
            collect(&child, &mut bytes);
            (bytes != VariantBytes::default()).then_some((name.as_ref(), bytes))
        })
        .collect()
}

/// The top-level columns whose layout carries a `wyrd.bloom.v1` layout, the
/// physical trace of the Bloom policy the object was written under.
#[must_use]
pub fn bloom_columns(footer: &Footer) -> std::collections::BTreeSet<String> {
    fn carries_bloom(layout: &LayoutRef) -> bool {
        layout.as_opt::<WyrdBloom>().is_some()
            || layout
                .children()
                .into_iter()
                .flatten()
                .any(|child| carries_bloom(&child))
    }
    let Ok(children) = footer.layout().children() else {
        return std::collections::BTreeSet::new();
    };
    footer
        .dtype()
        .as_struct_fields_opt()
        .map(|fields| fields.names().iter().collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .zip(children)
        .filter(|(_, child)| carries_bloom(child))
        .map(|(name, _)| name.to_string())
        .collect()
}

/// Uncompressed bytes the footer records for the top-level columns `covers`
/// selects, every leaf beneath each counted.
#[must_use]
pub fn column_bytes(footer: &Footer, covers: impl Fn(&str) -> bool) -> u64 {
    leaf_sizes(footer)
        .into_iter()
        .filter(|(names, _)| names.first().is_some_and(|name| covers(name)))
        .fold(0_u64, |sum, (_, size)| sum.saturating_add(size))
}

/// Decoded bytes per row of the top-level `columns` (every column when
/// `None`) of `schema`, from the footer's uncompressed sizes, rounded up.
///
/// Zero when the footer records no size for them or the object has no rows.
#[must_use]
pub fn row_bytes(footer: &Footer, schema: &Schema, columns: Option<&[usize]>) -> usize {
    let bytes = column_bytes(footer, |name| match columns {
        None => true,
        Some(columns) => columns.iter().any(|index| {
            schema
                .fields()
                .get(*index)
                .is_some_and(|field| field.name() == name)
        }),
    });
    let rows = footer.row_count();
    if rows == 0 {
        return 0;
    }
    usize::try_from(bytes.div_ceil(rows)).unwrap_or(usize::MAX)
}

/// Share of the object's Variant bytes left in residual `value` leaves.
///
/// The Parquet definition: over every Variant field at any Struct or List
/// depth, the root residual `value` bytes divided by the bytes of every leaf
/// of the field except `metadata`, which are the `value` and the whole
/// `typed_value` subtree. All sizes are uncompressed, as each
/// `wyrd.variant.v1` layout records them. `None` when the object holds no
/// such bytes.
#[must_use]
pub fn variant_residual_share(footer: &Footer) -> Option<f64> {
    let mut residual = 0_u64;
    let mut total = 0_u64;
    for (_, bytes) in variant_bytes(footer) {
        residual = residual.saturating_add(bytes.value);
        total = total
            .saturating_add(bytes.value)
            .saturating_add(bytes.typed_value);
    }
    if total == 0 {
        return None;
    }
    Some(residual.to_f64()? / total.to_f64()?)
}

#[cfg(test)]
mod tests {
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
}
